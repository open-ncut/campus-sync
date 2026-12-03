use crate::config::{AppConfig, SourceConfig};
use crate::driver::{FetchBatch, FetchOptions, UnifiedPost, driver_for};
use crate::media::{LocalizedMedia, MediaBatchStats, MediaLocalizer};
use crate::rate_limit::DriverRateLimiter;
use crate::store::{BackfillReport, IngestStats, SqliteStore};
use anyhow::Result;
use chrono::Utc;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{Semaphore, watch};
use tracing::{info, warn};

const CHALLENGE_POLL_INTERVAL_SECS: u64 = 10;

#[derive(Debug, Clone)]
pub struct SyncRunOptions {
    pub pages_override: Option<usize>,
    pub incremental: bool,
    pub with_comments_override: Option<bool>,
    pub download_media: bool,
    pub dry_run: bool,
    pub concurrency: usize,
    /// Ignore the media negative cache and retry URLs that are still cooling down.
    pub retry_media_failures: bool,
}

impl Default for SyncRunOptions {
    fn default() -> Self {
        Self {
            pages_override: None,
            incremental: false,
            with_comments_override: None,
            download_media: true,
            dry_run: false,
            concurrency: 2,
            retry_media_failures: false,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SourceSyncReport {
    pub source_key: String,
    pub driver: String,
    pub school_id: u64,
    pub school_name: String,
    pub dry_run: bool,
    pub posts_fetched: usize,
    pub posts_upserted: usize,
    pub comments_upserted: usize,
    pub media_downloaded: usize,
    pub media_cached: usize,
    pub media_failed: usize,
    /// URLs not attempted because a previous failure is still cooling down.
    pub media_cooldown_skipped: usize,
    pub bytes_downloaded: u64,
    pub warnings: Vec<String>,
    pub elapsed_ms: u128,
    pub error: Option<String>,
}

#[derive(Clone)]
pub struct SyncEngine {
    cfg: AppConfig,
    store: SqliteStore,
    media: MediaLocalizer,
    limiter: DriverRateLimiter,
    in_flight_blocking: Arc<AtomicUsize>,
    known_post_fresh_keys: Arc<Mutex<HashMap<String, HashMap<u64, i64>>>>,
}

struct BlockingCounterGuard(Arc<AtomicUsize>);

impl BlockingCounterGuard {
    fn enter(counter: &Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self(Arc::clone(counter))
    }
}

impl Drop for BlockingCounterGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl SyncEngine {
    pub fn new(cfg: AppConfig) -> Result<Self> {
        let store = SqliteStore::open(cfg.storage.clone())?;
        let media = MediaLocalizer::new(cfg.storage.blob_dir.clone(), cfg.media.clone())?;
        let limiter = DriverRateLimiter::new(Duration::from_millis(cfg.sync.rate_limit_ms));
        Ok(Self {
            cfg,
            store,
            media,
            limiter,
            in_flight_blocking: Arc::new(AtomicUsize::new(0)),
            known_post_fresh_keys: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    #[must_use]
    pub fn store(&self) -> &SqliteStore {
        &self.store
    }

    #[must_use]
    pub fn config(&self) -> &AppConfig {
        &self.cfg
    }

    fn known_fresh_keys_for(&self, source_key: &str) -> HashMap<u64, i64> {
        self.known_post_fresh_keys
            .lock()
            .ok()
            .and_then(|map| map.get(source_key).cloned())
            .unwrap_or_default()
    }

    fn record_synced_fresh_keys(&self, source_key: &str, keys: HashMap<u64, i64>) {
        if !keys.is_empty()
            && let Ok(mut guard) = self.known_post_fresh_keys.lock()
        {
            guard.entry(source_key.to_owned()).or_default().extend(keys);
        }
    }

    /// Localize logos for enabled sources (when media download is active) and register all
    /// configured sources into `sync_sources` for `open-campus-server`.
    pub async fn sync_source_registry(&self, download_media: bool, dry_run: bool) -> Result<()> {
        if dry_run {
            return Ok(());
        }
        let mut logo_cids = HashMap::new();
        if download_media && self.cfg.media.download_images {
            let logo_urls: Vec<String> = self
                .cfg
                .sources
                .values()
                .filter(|s| s.enabled)
                .filter_map(|s| s.logo_url.clone())
                .collect();
            if !logo_urls.is_empty() {
                let cached = self.store.lookup_media_cache(&logo_urls)?;
                let (localized, _stats) =
                    self.localize_media(None, &logo_urls, &cached, false).await;
                for (key, src) in &self.cfg.sources {
                    if let Some(url) = src.logo_url.as_deref() {
                        if let Some(item) = localized.get(url.trim()) {
                            logo_cids.insert(key.clone(), item.cid.clone());
                        } else if let Some(fallback) = crate::store::sqlite::fallback_media_url(url)
                        {
                            logo_cids.insert(key.clone(), fallback);
                        }
                    }
                }
            }
        }
        self.store.register_sources(&self.cfg, &logo_cids)?;
        Ok(())
    }

    /// Localize `urls` while honoring and updating the media negative cache.
    ///
    /// - URLs inside an active cooldown window are skipped unless `ignore_cooldown` is set.
    /// - Successful downloads clear their negative-cache rows.
    /// - Failed downloads are recorded with a retry deadline and full error text.
    async fn localize_media(
        &self,
        source_key: Option<&str>,
        urls: &[String],
        cached: &HashMap<String, LocalizedMedia>,
        ignore_cooldown: bool,
    ) -> (HashMap<String, LocalizedMedia>, MediaBatchStats) {
        let mut unique = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for url in urls {
            let trimmed = url.trim();
            if trimmed.is_empty() {
                continue;
            }
            if seen.insert(trimmed.to_owned()) {
                unique.push(trimmed.to_owned());
            }
        }

        let mut cooldown_skipped = 0usize;
        if !ignore_cooldown {
            match self.store.active_media_failures(&unique) {
                Ok(active) if !active.is_empty() => {
                    let before = unique.len();
                    // Never skip a URL that already resolves to a local blob; only skip URLs
                    // that would require an actual network request.
                    unique.retain(|url| {
                        cached.get(url).is_some_and(|hit| hit.file_path.exists())
                            || !active.contains_key(url)
                    });
                    cooldown_skipped = before - unique.len();
                }
                Ok(_) => {}
                Err(err) => warn!("Failed to read media failure cache: {err:#}"),
            }
        }

        let (localized, mut stats) = self.media.localize_batch(&unique, cached).await;
        stats.cooldown_skipped = cooldown_skipped;
        if let Err(err) = self.store.persist_localized_media(&localized) {
            warn!("Failed to persist media metadata: {err:#}");
        }
        if !stats.failures.is_empty()
            && let Err(err) = self
                .store
                .record_media_failures(source_key, &stats.failures)
        {
            warn!("Failed to record media failures: {err:#}");
        }
        (localized, stats)
    }

    /// One-time migration for databases populated before media localization became
    /// mandatory. Downloads legacy external URLs, rewrites every media reference to
    /// a local blob, and drops anything that cannot be localized.
    pub async fn backfill_media(
        &self,
        dry_run: bool,
        retry_media_failures: bool,
    ) -> Result<BackfillReport> {
        if !dry_run {
            self.sync_source_registry(true, false).await?;
        }

        let urls = self.store.legacy_media_urls()?;
        let cached = self.store.lookup_media_cache(&urls)?;
        let cached: HashMap<String, _> = cached
            .into_iter()
            .filter(|(_, media)| media.file_path.exists())
            .collect();
        let mut report = BackfillReport {
            dry_run,
            urls_found: urls.len(),
            urls_cached: cached.len(),
            ..BackfillReport::default()
        };
        if dry_run {
            return Ok(report);
        }

        let missing: Vec<String> = urls
            .into_iter()
            .filter(|url| !cached.contains_key(url))
            .collect();
        let mut media_map = cached;
        if !missing.is_empty() {
            let (localized, stats) = self
                .localize_media(None, &missing, &media_map, retry_media_failures)
                .await;
            report.urls_downloaded = stats.downloaded;
            report.urls_failed = stats.failed;
            report.urls_cooldown = stats.cooldown_skipped;
            report.failures = stats.failures.into_iter().map(|f| f.url).collect();
            media_map.extend(localized);
        }

        let db_report = self.store.apply_media_backfill(&media_map)?;
        report.posts_scanned = db_report.posts_scanned;
        report.posts_updated = db_report.posts_updated;
        report.images_kept = db_report.images_kept;
        report.images_dropped = db_report.images_dropped;
        report.users_scanned = db_report.users_scanned;
        report.users_updated = db_report.users_updated;
        report.avatars_dropped = db_report.avatars_dropped;
        report.banners_dropped = db_report.banners_dropped;
        report.external_identities_updated = db_report.external_identities_updated;
        report.external_avatars_dropped = db_report.external_avatars_dropped;
        Ok(report)
    }

    pub async fn sync_source(
        &self,
        source_key: &str,
        source_cfg: &SourceConfig,
        opts: &SyncRunOptions,
    ) -> SourceSyncReport {
        let started = Instant::now();
        let started_at = Utc::now().to_rfc3339();

        let pages = opts
            .pages_override
            .unwrap_or_else(|| source_cfg.effective_pages(&self.cfg.sync));
        let with_comments = opts
            .with_comments_override
            .unwrap_or_else(|| source_cfg.effective_with_comments(&self.cfg.sync));
        let all_comment_pages = source_cfg.effective_all_comment_pages(&self.cfg.sync);
        let since_id = if opts.incremental {
            self.store
                .get_last_post_id(source_key)
                .ok()
                .flatten()
                .and_then(|s| s.parse::<u64>().ok())
        } else {
            None
        };

        self.limiter.wait_turn(source_cfg.driver).await;

        let known_post_fresh_keys = if with_comments && all_comment_pages {
            self.known_fresh_keys_for(source_key)
        } else {
            HashMap::new()
        };

        let fetch_opts = FetchOptions {
            pages,
            with_comments,
            all_comment_pages,
            delay: Duration::from_millis(self.cfg.sync.rate_limit_ms),
            since_id,
            known_post_fresh_keys,
        };
        let src_clone = source_cfg.clone();
        let driver = driver_for(source_cfg.driver);
        let blocking_counter = Arc::clone(&self.in_flight_blocking);
        let fetch_res = tokio::task::spawn_blocking(move || {
            let _guard = BlockingCounterGuard::enter(&blocking_counter);
            driver.fetch_batch(&src_clone, &fetch_opts)
        })
        .await;

        let batch = match fetch_res {
            Ok(Ok(batch)) => batch,
            Ok(Err(err)) => {
                let msg = format!("{err:#}");
                if !opts.dry_run {
                    let _ = self
                        .store
                        .record_sync_error(source_key, source_cfg, &started_at, &msg);
                }
                return error_report(source_key, source_cfg, opts.dry_run, started, msg);
            }
            Err(join_err) => {
                let msg = format!("driver task panicked: {join_err}");
                if !opts.dry_run {
                    let _ = self
                        .store
                        .record_sync_error(source_key, source_cfg, &started_at, &msg);
                }
                return error_report(source_key, source_cfg, opts.dry_run, started, msg);
            }
        };

        self.process_batch(source_key, source_cfg, opts, batch, started, &started_at)
            .await
    }

    async fn process_batch(
        &self,
        source_key: &str,
        source_cfg: &SourceConfig,
        opts: &SyncRunOptions,
        batch: FetchBatch,
        started: Instant,
        started_at: &str,
    ) -> SourceSyncReport {
        let posts_fetched = batch.posts.len();
        let urls = collect_media_urls(
            &batch.posts,
            self.cfg.media.download_images,
            self.cfg.media.download_avatars,
        );

        let (media_map, media_stats) = if !opts.dry_run && !urls.is_empty() {
            let cached = self.store.lookup_media_cache(&urls).unwrap_or_default();
            if opts.download_media {
                self.localize_media(Some(source_key), &urls, &cached, opts.retry_media_failures)
                    .await
            } else {
                // Preserve already-localized blob CIDs from media_cache even when --no-media is passed.
                let stats = MediaBatchStats {
                    cache_hits: cached.len(),
                    ..MediaBatchStats::default()
                };
                (cached, stats)
            }
        } else {
            (HashMap::new(), MediaBatchStats::default())
        };

        if opts.dry_run {
            let comments_count: usize = batch.posts.iter().map(|p| p.comments.len()).sum();
            return SourceSyncReport {
                source_key: source_key.to_owned(),
                driver: source_cfg.driver.as_str().to_owned(),
                school_id: source_cfg.school_id,
                school_name: source_cfg.school_name.clone(),
                dry_run: true,
                posts_fetched,
                posts_upserted: posts_fetched,
                comments_upserted: comments_count,
                media_downloaded: urls.len(),
                media_cached: 0,
                media_failed: 0,
                media_cooldown_skipped: 0,
                bytes_downloaded: 0,
                warnings: batch.warnings,
                elapsed_ms: started.elapsed().as_millis(),
                error: None,
            };
        }

        let ingest = match self
            .store
            .ingest_posts(source_key, source_cfg, &batch.posts, &media_map)
        {
            Ok(stats) => stats,
            Err(err) => {
                let msg = format!("ingest failed: {err:#}");
                let _ = self
                    .store
                    .record_sync_error(source_key, source_cfg, started_at, &msg);
                return error_report(source_key, source_cfg, false, started, msg);
            }
        };

        self.record_synced_fresh_keys(source_key, batch.synced_post_fresh_keys);

        let prev_last = self.store.get_last_post_id(source_key).ok().flatten();
        let newest_id = compute_next_last_post_id(&batch.posts, prev_last.as_deref());
        let saved = self.store.record_sync_success(
            source_key,
            source_cfg,
            newest_id.as_deref(),
            started_at,
            posts_fetched,
            &ingest,
            media_stats.downloaded,
            media_stats.cache_hits,
            media_stats.failed,
            media_stats.cooldown_skipped,
            &batch.warnings,
            media_stats.bytes_downloaded,
        );
        let error = saved.err().map(|err| {
            let message = format!("failed to record sync success: {err:#}");
            let _ = self
                .store
                .record_sync_error(source_key, source_cfg, started_at, &message);
            message
        });

        SourceSyncReport {
            source_key: source_key.to_owned(),
            driver: source_cfg.driver.as_str().to_owned(),
            school_id: source_cfg.school_id,
            school_name: source_cfg.school_name.clone(),
            dry_run: false,
            posts_fetched,
            posts_upserted: ingest.posts_upserted,
            comments_upserted: ingest.comments_upserted,
            media_downloaded: media_stats.downloaded,
            media_cached: media_stats.cache_hits,
            media_failed: media_stats.failed,
            media_cooldown_skipped: media_stats.cooldown_skipped,
            bytes_downloaded: media_stats.bytes_downloaded,
            warnings: batch.warnings,
            elapsed_ms: started.elapsed().as_millis(),
            error,
        }
    }

    pub async fn sync_many(
        &self,
        targets: Vec<(String, SourceConfig)>,
        opts: &SyncRunOptions,
    ) -> Result<Vec<SourceSyncReport>> {
        if !opts.dry_run {
            self.store.repair_imported_post_text()?;
        }
        self.sync_source_registry(opts.download_media, opts.dry_run)
            .await?;

        let sem = Arc::new(Semaphore::new(opts.concurrency.max(1)));
        let mut handles = Vec::with_capacity(targets.len());
        for (key, src) in targets {
            let permit = Arc::clone(&sem);
            let engine = self.clone();
            let run_opts = opts.clone();
            handles.push(tokio::spawn(async move {
                let _guard = permit.acquire_owned().await.ok();
                engine.sync_source(&key, &src, &run_opts).await
            }));
        }

        let mut reports = Vec::with_capacity(handles.len());
        for handle in handles {
            if let Ok(report) = handle.await {
                reports.push(report);
            }
        }
        if !opts.dry_run
            && let Err(err) = self.poll_pending_challenges().await
        {
            warn!("Pending claim challenge poll failed: {err:#}");
        }
        Ok(reports)
    }

    fn resolve_source_for_challenge(
        &self,
        platform: &str,
        preferred_source_key: Option<&str>,
    ) -> Option<(String, SourceConfig)> {
        if let Some(key) = preferred_source_key
            && let Some(src) = self.cfg.sources.get(key)
            && src.enabled
            && src.driver.as_str() == platform
        {
            return Some((key.to_owned(), src.clone()));
        }
        self.cfg
            .sources
            .iter()
            .find(|(_, src)| src.enabled && src.driver.as_str() == platform)
            .map(|(k, v)| (k.clone(), v.clone()))
    }

    /// Directly poll comments for target posts referenced by unexpired, unverified
    /// `claim_challenges` rows so verification works even when the target post is
    /// no longer on page 1 of the upstream timeline.
    pub async fn poll_pending_challenges(&self) -> Result<usize> {
        let targets = self.store.list_pending_challenge_targets()?;
        if targets.is_empty() {
            return Ok(0);
        }

        let delay = Duration::from_millis(self.cfg.sync.rate_limit_ms);
        let mut total_verified = 0usize;

        for target in targets {
            let Ok(post_id) = target.target_post_id.parse::<u64>() else {
                continue;
            };
            let Some((source_key, src_cfg)) =
                self.resolve_source_for_challenge(&target.platform, target.source_key.as_deref())
            else {
                continue;
            };

            self.limiter.wait_turn(src_cfg.driver).await;
            let driver = driver_for(src_cfg.driver);
            let blocking_counter = Arc::clone(&self.in_flight_blocking);
            let src_clone = src_cfg.clone();
            let fetch_res = tokio::task::spawn_blocking(move || {
                let _guard = BlockingCounterGuard::enter(&blocking_counter);
                driver.fetch_post_comments(&src_clone, post_id, delay)
            })
            .await;

            let comments = match fetch_res {
                Ok(Ok(comments)) => comments,
                Ok(Err(err)) => {
                    warn!(
                        "[{source_key}] pending challenge poll failed for {}:post:{post_id}: {err:#}",
                        target.platform
                    );
                    continue;
                }
                Err(join_err) => {
                    warn!(
                        "[{source_key}] pending challenge poll panicked for {}:post:{post_id}: {join_err}",
                        target.platform
                    );
                    continue;
                }
            };

            match self
                .store
                .record_challenge_comments(&target.platform, &comments)
            {
                Ok(verified) if verified > 0 => {
                    info!(
                        "[{source_key}] verified {verified} pending claim challenge(s) on {}:post:{post_id}",
                        target.platform
                    );
                    total_verified += verified;
                }
                Ok(_) => {}
                Err(err) => {
                    warn!(
                        "[{source_key}] failed to record claim verification for {}:post:{post_id}: {err:#}",
                        target.platform
                    );
                }
            }
        }

        Ok(total_verified)
    }

    /// Run rclone-like continuous daemon loop with per-source intervals and graceful Ctrl+C shutdown.
    #[allow(clippy::too_many_lines)]
    pub async fn run_daemon(&self, opts: SyncRunOptions) -> Result<()> {
        if !opts.dry_run {
            self.store.repair_imported_post_text()?;
        }
        self.sync_source_registry(opts.download_media, false)
            .await?;

        let enabled: Vec<(String, SourceConfig)> = self
            .cfg
            .sources
            .iter()
            .filter(|(_, s)| s.enabled)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        if enabled.is_empty() {
            warn!("No enabled sources in config; daemon has nothing to sync.");
            return Ok(());
        }

        info!(
            "campus-sync daemon started with {} enabled source(s) -> DB {}",
            enabled.len(),
            self.cfg.storage.db_path.display()
        );

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let mut handles = Vec::with_capacity(enabled.len() + 1);

        {
            let engine = self.clone();
            let mut rx = shutdown_rx.clone();
            handles.push(tokio::spawn(async move {
                loop {
                    if *rx.borrow() {
                        break;
                    }
                    let poll_res = tokio::select! {
                        res = engine.poll_pending_challenges() => Some(res),
                        _ = rx.changed() => None,
                    };
                    match poll_res {
                        None => {
                            info!("[claim-challenges] cancelled in-flight poll on shutdown");
                            break;
                        }
                        Some(Err(err)) => {
                            warn!("[claim-challenges] poll error: {err:#}");
                        }
                        Some(Ok(_)) => {}
                    }
                    tokio::select! {
                        () = tokio::time::sleep(Duration::from_secs(CHALLENGE_POLL_INTERVAL_SECS)) => {}
                        _ = rx.changed() => {
                            if *rx.borrow() {
                                info!("[claim-challenges] shutting down poller");
                                break;
                            }
                        }
                    }
                }
            }));
        }

        for (key, src) in enabled {
            let engine = self.clone();
            let mut rx = shutdown_rx.clone();
            let base_opts = opts.clone();
            let interval_secs = src.effective_interval_secs(&self.cfg.sync);

            handles.push(tokio::spawn(async move {
                let mut first = true;
                loop {
                    if *rx.borrow() {
                        break;
                    }
                    let mut cycle_opts = base_opts.clone();
                    if !first && cycle_opts.pages_override.is_none() {
                        cycle_opts.pages_override = Some(1);
                    }
                    first = false;

                    let maybe_report = tokio::select! {
                        report = engine.sync_source(&key, &src, &cycle_opts) => Some(report),
                        _ = rx.changed() => None,
                    };
                    let Some(report) = maybe_report else {
                        info!("[{key}] cancelled in-flight sync on shutdown");
                        break;
                    };

                    if let Some(err) = &report.error {
                        warn!(
                            "[{}] sync error ({}ms): {}",
                            report.source_key, report.elapsed_ms, err
                        );
                    } else {
                        info!(
                            "[{}] synced: posts={}/{}, comments={}, media=+{} (cached={}, failed={}, cooldown={}, bytes={}), {}ms",
                            report.source_key,
                            report.posts_upserted,
                            report.posts_fetched,
                            report.comments_upserted,
                            report.media_downloaded,
                            report.media_cached,
                            report.media_failed,
                            report.media_cooldown_skipped,
                            report.bytes_downloaded,
                            report.elapsed_ms,
                        );
                        for warning in &report.warnings {
                            warn!("[{}] {warning}", report.source_key);
                        }
                    }

                    tokio::select! {
                        () = tokio::time::sleep(Duration::from_secs(interval_secs)) => {}
                        _ = rx.changed() => {
                            if *rx.borrow() {
                                info!("[{key}] shutting down worker");
                                break;
                            }
                        }
                    }
                }
            }));
        }

        wait_for_shutdown_signal().await?;
        info!("Received shutdown signal; stopping campus-sync daemon...");
        let _ = shutdown_tx.send(true);

        let drain = async {
            for handle in handles {
                let _ = handle.await;
            }
        };
        let drained = tokio::time::timeout(Duration::from_secs(3), drain)
            .await
            .is_ok();
        let _ = self.store.flush_checkpoint();

        if !drained || self.in_flight_blocking.load(Ordering::Acquire) > 0 {
            info!(
                "campus-sync daemon flushed SQLite WAL; exiting immediately while blocking HTTP fetch detaches."
            );
            std::process::exit(0);
        }

        info!("campus-sync daemon stopped cleanly.");
        Ok(())
    }
}

async fn wait_for_shutdown_signal() -> Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate())?;
        tokio::select! {
            res = tokio::signal::ctrl_c() => {
                res?;
            }
            _ = sigterm.recv() => {}
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await?;
        Ok(())
    }
}

fn error_report(
    source_key: &str,
    source_cfg: &SourceConfig,
    dry_run: bool,
    started: Instant,
    error: String,
) -> SourceSyncReport {
    SourceSyncReport {
        source_key: source_key.to_owned(),
        driver: source_cfg.driver.as_str().to_owned(),
        school_id: source_cfg.school_id,
        school_name: source_cfg.school_name.clone(),
        dry_run,
        posts_fetched: 0,
        posts_upserted: 0,
        comments_upserted: 0,
        media_downloaded: 0,
        media_cached: 0,
        media_failed: 0,
        media_cooldown_skipped: 0,
        bytes_downloaded: 0,
        warnings: vec![],
        elapsed_ms: started.elapsed().as_millis(),
        error: Some(error),
    }
}

fn collect_media_urls(
    posts: &[UnifiedPost],
    include_images: bool,
    include_avatars: bool,
) -> Vec<String> {
    let mut urls = Vec::new();
    for post in posts {
        if include_images {
            urls.extend(post.images.iter().take(4).cloned());
        }
        if include_avatars
            && let Some(av) = &post.author_avatar
            && !av.trim().is_empty()
        {
            urls.push(av.clone());
        }
        for c in &post.comments {
            if include_images {
                urls.extend(c.images.iter().take(4).cloned());
            }
            if include_avatars
                && let Some(av) = &c.author_avatar
                && !av.trim().is_empty()
            {
                urls.push(av.clone());
            }
        }
    }
    urls
}

fn compute_next_last_post_id(posts: &[UnifiedPost], prev: Option<&str>) -> Option<String> {
    let prev_num = prev.and_then(|s| s.parse::<u64>().ok());
    let max_non_pinned = posts
        .iter()
        .filter(|p| !p.is_pinned)
        .filter_map(|p| p.id.parse::<u64>().ok())
        .max();
    let best = match (prev_num, max_non_pinned) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    best.map(|n| n.to_string())
        .or_else(|| prev.map(ToOwned::to_owned))
}

#[allow(dead_code)]
fn _assert_ingest_stats_used(_: &IngestStats) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{DriverKind, StorageConfig};

    #[tokio::test]
    async fn failed_run_record_is_reported_and_the_batch_can_be_retried() {
        let dir = tempfile::tempdir().unwrap();
        let engine = SyncEngine::new(AppConfig {
            storage: StorageConfig {
                db_path: dir.path().join("campus.db"),
                blob_dir: dir.path().join("blobs"),
                ..StorageConfig::default()
            },
            ..AppConfig::default()
        })
        .unwrap();
        let db = rusqlite::Connection::open(&engine.cfg.storage.db_path).unwrap();
        db.execute_batch(
            "CREATE TRIGGER reject_success BEFORE INSERT ON sync_runs WHEN NEW.status = 'ok'
             BEGIN SELECT RAISE(ABORT, 'cannot save run'); END",
        )
        .unwrap();
        let key = "ncut-xym";
        let post = UnifiedPost {
            id: "42".into(),
            driver: DriverKind::Xym,
            school_id: 3,
            author: "同学".into(),
            author_id: Some(1),
            author_avatar: None,
            is_anonymous: false,
            title: None,
            topic_id: None,
            content: "北门开放".into(),
            tags: vec![],
            images: vec![],
            created_at: Utc::now(),
            is_pinned: false,
            like_count: 0,
            comments: vec![],
        };
        let batch = FetchBatch {
            posts: vec![post],
            warnings: vec![],
            synced_post_fresh_keys: HashMap::new(),
        };
        let opts = SyncRunOptions::default();
        let started_at = Utc::now().to_rfc3339();
        let run = || {
            engine.process_batch(
                key,
                &engine.cfg.sources[key],
                &opts,
                batch.clone(),
                Instant::now(),
                &started_at,
            )
        };
        let failed = run().await;
        assert_eq!(failed.posts_upserted, 1);
        assert!(failed.error.unwrap().contains("cannot save run"));
        assert_eq!(engine.store.get_last_post_id(key).unwrap(), None);
        assert_eq!(engine.store.recent_runs(1).unwrap()[0].status, "error");

        db.execute_batch("DROP TRIGGER reject_success").unwrap();
        assert!(run().await.error.is_none());
        assert_eq!(
            engine.store.get_last_post_id(key).unwrap().as_deref(),
            Some("42")
        );
        assert_eq!(engine.store.recent_runs(1).unwrap()[0].status, "ok");
    }
}
