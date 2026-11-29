use crate::config::MediaConfig;
use crate::store::cid::cid_from_bytes;
use anyhow::{Context, Result, bail};
use reqwest::Client;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;

#[derive(Debug, Clone)]
pub struct LocalizedMedia {
    pub url: String,
    pub cid: String,
    pub mime_type: String,
    pub size: usize,
    pub file_path: PathBuf,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub from_cache: bool,
}

/// Cooldown for failures that will not recover without upstream changes:
/// 4xx responses (except 408/429), certificate mismatches, malformed URLs.
pub const PERMANENT_MEDIA_FAILURE_COOLDOWN_SECS: i64 = 24 * 60 * 60;
/// Cooldown for transient failures: timeouts, 5xx, 429, connection resets.
pub const TRANSIENT_MEDIA_FAILURE_COOLDOWN_SECS: i64 = 60 * 60;

#[derive(Debug, Clone)]
pub struct MediaFailure {
    pub url: String,
    pub error: String,
    /// `true` for failures that are unlikely to heal soon (4xx, TLS certificate mismatch).
    pub permanent: bool,
    pub cooldown_secs: i64,
}

#[derive(Debug, Default, Clone)]
pub struct MediaBatchStats {
    pub downloaded: usize,
    pub cache_hits: usize,
    pub failed: usize,
    /// URLs skipped because they are inside an active negative-cache window.
    pub cooldown_skipped: usize,
    pub bytes_downloaded: u64,
    pub failures: Vec<MediaFailure>,
}

#[derive(Debug)]
pub struct DownloadError {
    pub error: anyhow::Error,
    /// Whether a later sync attempt might succeed without upstream changes.
    pub retryable: bool,
}

#[derive(Clone)]
pub struct MediaLocalizer {
    blob_dir: PathBuf,
    cfg: MediaConfig,
    #[cfg(test)]
    allow_loopback: bool,
}

impl MediaLocalizer {
    pub fn new(blob_dir: PathBuf, cfg: MediaConfig) -> Result<Self> {
        Ok(Self {
            blob_dir,
            cfg,
            #[cfg(test)]
            allow_loopback: false,
        })
    }

    #[cfg(test)]
    #[must_use]
    pub fn with_loopback_allowed(mut self) -> Self {
        self.allow_loopback = true;
        self
    }

    #[must_use]
    pub fn blob_dir(&self) -> &Path {
        &self.blob_dir
    }

    /// Download a single URL (with transient retry) and store it content-addressed in `blob_dir`.
    pub async fn download_one(
        &self,
        url: &str,
    ) -> std::result::Result<LocalizedMedia, DownloadError> {
        let normalized = normalize_media_url(url);
        let parsed = reqwest::Url::parse(&normalized).map_err(|e| DownloadError {
            error: anyhow::Error::new(e).context(format!("invalid URL: {url}")),
            retryable: false,
        })?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(DownloadError {
                error: anyhow::anyhow!("unsupported media URL scheme: {}", parsed.scheme()),
                retryable: false,
            });
        }

        #[cfg(not(test))]
        let allow_loopback = false;
        #[cfg(test)]
        let allow_loopback = self.allow_loopback;

        let max_attempts = 2u32;
        let mut last_err = None;
        for attempt in 0..max_attempts {
            if attempt > 0 {
                let backoff = Duration::from_millis(300 * (1u64 << (attempt - 1)));
                tokio::time::sleep(backoff).await;
            }
            match self.download_once(url, &parsed, allow_loopback).await {
                Ok(media) => return Ok(media),
                Err((err, retryable)) if retryable && attempt + 1 < max_attempts => {
                    last_err = Some(err);
                }
                Err((err, retryable)) => {
                    return Err(DownloadError {
                        error: err,
                        retryable,
                    });
                }
            }
        }
        Err(DownloadError {
            error: last_err.unwrap_or_else(|| anyhow::anyhow!("media download failed for {url}")),
            retryable: true,
        })
    }

    #[allow(clippy::too_many_lines)]
    async fn download_once(
        &self,
        original_url: &str,
        parsed: &reqwest::Url,
        allow_loopback: bool,
    ) -> std::result::Result<LocalizedMedia, (anyhow::Error, bool)> {
        let mut current = parsed.clone();
        let mut redirects = 0usize;
        let resp = loop {
            let (host, port) = media_target(&current, allow_loopback).map_err(|e| (e, false))?;
            // DNS failures are often transient; let the negative cache retry them sooner.
            let addrs = resolve_public_addrs(&host, port, allow_loopback)
                .await
                .map_err(|e| (e, true))?;
            let client = Client::builder()
                .resolve_to_addrs(&host, &addrs)
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(self.cfg.timeout_secs.max(5)))
                .user_agent(concat!("campus-sync/", env!("CARGO_PKG_VERSION")))
                .build()
                .map_err(|e| {
                    (
                        anyhow::Error::new(e).context("failed to build media HTTP client"),
                        false,
                    )
                })?;
            let resp = client
                .get(current.clone())
                .header(reqwest::header::ACCEPT, "image/*,*/*;q=0.8")
                .send()
                .await
                .map_err(|e| {
                    // A certificate mismatch will not heal on its own; everything else that
                    // looks like a connection problem may be transient.
                    let retryable = (e.is_timeout() || e.is_connect() || e.is_request())
                        && !is_certificate_error(&e);
                    (
                        anyhow::Error::new(e)
                            .context(format!("HTTP GET failed for {original_url}")),
                        retryable,
                    )
                })?;

            if resp.status().is_redirection() {
                if redirects >= 5 {
                    return Err((
                        anyhow::anyhow!("too many redirects for {original_url}"),
                        false,
                    ));
                }
                let Some(location) = resp
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|value| value.to_str().ok())
                else {
                    return Err((
                        anyhow::anyhow!("redirect without Location for {original_url}"),
                        false,
                    ));
                };
                current = current.join(location).map_err(|e| {
                    (
                        anyhow::Error::new(e)
                            .context(format!("invalid redirect target for {original_url}")),
                        false,
                    )
                })?;
                redirects += 1;
                continue;
            }
            break resp;
        };

        let status = resp.status();
        if !status.is_success() {
            let retryable =
                status.as_u16() == 408 || status.as_u16() == 429 || status.is_server_error();
            return Err((
                anyhow::anyhow!("media HTTP status {status} for {original_url}"),
                retryable,
            ));
        }

        if let Some(len) = resp.content_length()
            && len > self.cfg.max_image_bytes as u64
        {
            return Err((
                anyhow::anyhow!(
                    "media too large ({len} bytes > max {}) for {original_url}",
                    self.cfg.max_image_bytes
                ),
                false,
            ));
        }

        let header_mime = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split(';').next())
            .map(|s| s.trim().to_ascii_lowercase());

        let bytes = resp.bytes().await.map_err(|e| {
            (
                anyhow::Error::new(e)
                    .context(format!("failed reading response body for {original_url}")),
                true,
            )
        })?;
        if bytes.is_empty() {
            return Err((
                anyhow::anyhow!("empty media body for {original_url}"),
                false,
            ));
        }
        if bytes.len() > self.cfg.max_image_bytes {
            return Err((
                anyhow::anyhow!(
                    "media body exceeded max size ({} > {}) for {original_url}",
                    bytes.len(),
                    self.cfg.max_image_bytes
                ),
                false,
            ));
        }

        let detected = sniff_image_info(&bytes);
        let mime_type = match detected.mime {
            Some(m) => m.to_owned(),
            None => match header_mime.as_deref() {
                Some(m)
                    if m.starts_with("image/")
                        && !matches!(m, "image/svg+xml" | "image/svg" | "image/xml") =>
                {
                    m.to_owned()
                }
                _ => {
                    return Err((
                        anyhow::anyhow!("non-image media payload for {original_url}"),
                        false,
                    ));
                }
            },
        };

        let cid = cid_from_bytes(&bytes);
        let file_path = self
            .write_blob_atomic(&cid, &bytes)
            .await
            .map_err(|e| (e, false))?;

        Ok(LocalizedMedia {
            url: original_url.to_owned(),
            cid,
            mime_type,
            size: bytes.len(),
            file_path,
            width: detected.width,
            height: detected.height,
            from_cache: false,
        })
    }

    async fn write_blob_atomic(&self, cid: &str, bytes: &[u8]) -> Result<PathBuf> {
        tokio::fs::create_dir_all(&self.blob_dir)
            .await
            .with_context(|| format!("failed to create blob_dir {}", self.blob_dir.display()))?;
        let canonical_dir = tokio::fs::canonicalize(&self.blob_dir)
            .await
            .unwrap_or_else(|_| self.blob_dir.clone());
        let dest = canonical_dir.join(cid);
        if tokio::fs::try_exists(&dest).await.unwrap_or(false) {
            return Ok(dest);
        }
        let tmp_name = format!(
            ".{cid}.{}.tmp",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        );
        let tmp = canonical_dir.join(tmp_name);
        tokio::fs::write(&tmp, bytes)
            .await
            .with_context(|| format!("failed writing temp blob {}", tmp.display()))?;
        if let Err(err) = tokio::fs::rename(&tmp, &dest).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            if tokio::fs::try_exists(&dest).await.unwrap_or(false) {
                return Ok(dest);
            }
            return Err(err).with_context(|| format!("failed renaming blob {}", dest.display()));
        }
        Ok(dest)
    }

    /// Concurrently localize a deduplicated set of URLs, skipping any already present in `cached`.
    pub async fn localize_batch(
        &self,
        urls: &[String],
        cached: &HashMap<String, LocalizedMedia>,
    ) -> (HashMap<String, LocalizedMedia>, MediaBatchStats) {
        let mut results: HashMap<String, LocalizedMedia> = HashMap::new();
        let mut stats = MediaBatchStats::default();
        let mut unique_to_fetch = Vec::new();
        let mut seen = HashSet::new();

        for url in urls {
            let trimmed = url.trim();
            if trimmed.is_empty()
                || !(trimmed.starts_with("http://")
                    || trimmed.starts_with("https://")
                    || trimmed.starts_with("//"))
                || !seen.insert(trimmed.to_owned())
            {
                continue;
            }
            if let Some(hit) = cached.get(trimmed)
                && hit.file_path.exists()
            {
                stats.cache_hits += 1;
                results.insert(trimmed.to_owned(), hit.clone());
                continue;
            }
            unique_to_fetch.push(trimmed.to_owned());
        }

        if unique_to_fetch.is_empty() {
            return (results, stats);
        }

        let sem = Arc::new(Semaphore::new(self.cfg.concurrency.max(1)));
        let mut handles = Vec::with_capacity(unique_to_fetch.len());

        for url in unique_to_fetch {
            let permit = Arc::clone(&sem);
            let localizer = self.clone();
            handles.push(tokio::spawn(async move {
                let Ok(_guard) = permit.acquire_owned().await else {
                    return (
                        url,
                        Err(DownloadError {
                            error: anyhow::anyhow!("media semaphore closed"),
                            retryable: true,
                        }),
                    );
                };
                let res = localizer.download_one(&url).await;
                (url, res)
            }));
        }

        for handle in handles {
            match handle.await {
                Ok((url, Ok(media))) => {
                    stats.downloaded += 1;
                    stats.bytes_downloaded += media.size as u64;
                    results.insert(url, media);
                }
                Ok((url, Err(failure))) => {
                    stats.failed += 1;
                    // `{:#}` keeps the full anyhow context chain (TLS/DNS/status), which is
                    // essential for diagnosing permanently broken upstream media.
                    let message = format!("{:#}", failure.error);
                    tracing::warn!("Media download failed for {url}: {message}");
                    stats.failures.push(MediaFailure {
                        url,
                        error: message,
                        permanent: !failure.retryable,
                        cooldown_secs: if failure.retryable {
                            TRANSIENT_MEDIA_FAILURE_COOLDOWN_SECS
                        } else {
                            PERMANENT_MEDIA_FAILURE_COOLDOWN_SECS
                        },
                    });
                }
                Err(join_err) => {
                    stats.failed += 1;
                    tracing::warn!("Media download task panicked: {join_err}");
                }
            }
        }

        (results, stats)
    }
}

/// Walk the error source chain looking for a TLS/SSL certificate failure.
fn is_certificate_error(err: &reqwest::Error) -> bool {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(current) = source {
        let text = current.to_string().to_ascii_lowercase();
        if text.contains("certificate") {
            return true;
        }
        source = current.source();
    }
    false
}

fn normalize_media_url(url: &str) -> String {
    let trimmed = url.trim();
    if let Some(rest) = trimmed.strip_prefix("//") {
        format!("https://{rest}")
    } else {
        trimmed.to_owned()
    }
}

fn media_target(url: &reqwest::Url, allow_loopback: bool) -> Result<(String, u16)> {
    if !matches!(url.scheme(), "http" | "https") {
        bail!("unsupported media URL scheme: {}", url.scheme());
    }
    let host = url.host_str().context("media URL has no host")?;
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    if !allow_loopback && is_forbidden_host(Some(host)) {
        bail!("blocked private/loopback media host: {host}");
    }
    let port = url
        .port_or_known_default()
        .context("media URL has no port")?;
    Ok((host.to_owned(), port))
}

async fn resolve_public_addrs(
    host: &str,
    port: u16,
    allow_loopback: bool,
) -> Result<Vec<std::net::SocketAddr>> {
    let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .with_context(|| format!("DNS lookup failed for media host {host}"))?
        .collect();
    if addrs.is_empty() {
        bail!("DNS lookup returned no addresses for media host {host}");
    }
    if !allow_loopback {
        let host_is_ip_literal = host.parse::<std::net::IpAddr>().is_ok();
        for addr in &addrs {
            let ip = addr.ip();
            // TUN/fake-ip proxy ranges (Clash/Mihomo/sing-box) are legitimate for
            // hostnames; only reject them when the URL used a literal IP.
            if is_private_media_ip(ip) && (host_is_ip_literal || !is_fake_ip(ip)) {
                bail!("blocked media host {host}: resolved to private address {ip}");
            }
        }
    }
    Ok(addrs)
}

fn is_fake_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let octets = v4.octets();
            octets[0] == 198 && (octets[1] & 0xfe) == 18
        }
        std::net::IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .is_some_and(|v4| is_fake_ip(std::net::IpAddr::V4(v4))),
    }
}

fn is_private_media_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let octets = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || (octets[0] == 100 && (octets[1] & 0xc0) == 64)
                || (octets[0] == 198 && (octets[1] & 0xfe) == 18)
                || (octets[0] & 0xf0) == 240
                || octets[0] == 0
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_private_media_ip(std::net::IpAddr::V4(v4));
            }
            let segs = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (segs[0] & 0xfe00) == 0xfc00
                || (segs[0] & 0xffc0) == 0xfe80
        }
    }
}

#[allow(clippy::case_sensitive_file_extension_comparisons)]
fn is_forbidden_host(host: Option<&str>) -> bool {
    let Some(h) = host else {
        return true;
    };
    let lower = h
        .trim_matches(|c| c == '[' || c == ']')
        .to_ascii_lowercase();
    if lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
    {
        return true;
    }
    if let Ok(ip) = lower.parse::<std::net::IpAddr>() {
        return is_private_media_ip(ip);
    }
    false
}

#[derive(Debug, Default)]
struct ImageInfo {
    mime: Option<&'static str>,
    width: Option<u32>,
    height: Option<u32>,
}

/// Lightweight magic-byte & dimension sniffer for PNG, GIF, JPEG, and WebP.
fn sniff_image_info(data: &[u8]) -> ImageInfo {
    // PNG: 8-byte signature + IHDR chunk (width @ 16..20, height @ 20..24)
    if data.len() >= 24 && &data[0..8] == b"\x89PNG\r\n\x1a\n" && &data[12..16] == b"IHDR" {
        let w = u32::from_be_bytes([data[16], data[17], data[18], data[19]]);
        let h = u32::from_be_bytes([data[20], data[21], data[22], data[23]]);
        return ImageInfo {
            mime: Some("image/png"),
            width: (w > 0).then_some(w),
            height: (h > 0).then_some(h),
        };
    }

    // GIF: "GIF87a" or "GIF89a", little-endian u16 width @ 6..8, height @ 8..10
    if data.len() >= 10 && (&data[0..6] == b"GIF87a" || &data[0..6] == b"GIF89a") {
        let w = u32::from(u16::from_le_bytes([data[6], data[7]]));
        let h = u32::from(u16::from_le_bytes([data[8], data[9]]));
        return ImageInfo {
            mime: Some("image/gif"),
            width: (w > 0).then_some(w),
            height: (h > 0).then_some(h),
        };
    }

    // WebP: "RIFF" <4> "WEBP"
    if data.len() >= 30 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        let (width, height) = parse_webp_dimensions(data);
        return ImageInfo {
            mime: Some("image/webp"),
            width,
            height,
        };
    }

    // JPEG: starts with 0xFF 0xD8
    if data.len() >= 4 && data[0] == 0xFF && data[1] == 0xD8 {
        let (width, height) = parse_jpeg_dimensions(data);
        return ImageInfo {
            mime: Some("image/jpeg"),
            width,
            height,
        };
    }

    ImageInfo::default()
}

fn parse_jpeg_dimensions(data: &[u8]) -> (Option<u32>, Option<u32>) {
    let mut i = 2usize;
    while i + 3 < data.len() {
        if data[i] != 0xFF {
            i += 1;
            continue;
        }
        while i < data.len() && data[i] == 0xFF {
            i += 1;
        }
        if i >= data.len() {
            break;
        }
        let marker = data[i];
        i += 1;
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        if (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
            continue;
        }
        if i + 2 > data.len() {
            break;
        }
        let seg_len = usize::from(u16::from_be_bytes([data[i], data[i + 1]]));
        if seg_len < 2 || i + seg_len > data.len() {
            break;
        }
        // SOF0..SOF3, SOF5..SOF7, SOF9..SOF11, SOF13..SOF15
        let is_sof = matches!(
            marker,
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
        );
        if is_sof && seg_len >= 7 {
            let h = u32::from(u16::from_be_bytes([data[i + 3], data[i + 4]]));
            let w = u32::from(u16::from_be_bytes([data[i + 5], data[i + 6]]));
            return ((w > 0).then_some(w), (h > 0).then_some(h));
        }
        i += seg_len;
    }
    (None, None)
}

fn parse_webp_dimensions(data: &[u8]) -> (Option<u32>, Option<u32>) {
    match &data[12..16] {
        b"VP8X" if data.len() >= 30 => {
            let w = 1
                + (u32::from(data[24]) | (u32::from(data[25]) << 8) | (u32::from(data[26]) << 16));
            let h = 1
                + (u32::from(data[27]) | (u32::from(data[28]) << 8) | (u32::from(data[29]) << 16));
            (Some(w), Some(h))
        }
        b"VP8 " if data.len() >= 30 && &data[23..26] == b"\x9d\x01\x2a" => {
            let w = u32::from(u16::from_le_bytes([data[26], data[27]]) & 0x3FFF);
            let h = u32::from(u16::from_le_bytes([data[28], data[29]]) & 0x3FFF);
            ((w > 0).then_some(w), (h > 0).then_some(h))
        }
        b"VP8L" if data.len() >= 25 && data[20] == 0x2F => {
            let bits = u32::from_le_bytes([data[21], data[22], data[23], data[24]]);
            let w = (bits & 0x3FFF) + 1;
            let h = ((bits >> 14) & 0x3FFF) + 1;
            (Some(w), Some(h))
        }
        _ => (None, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    // Minimal valid 2x3 PNG header + bytes
    const SAMPLE_PNG: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
        b'R', 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x03, 0x08, 0x02, 0x00, 0x00, 0x00,
    ];

    #[test]
    fn rejects_private_media_targets() {
        for raw in [
            "http://127.0.0.1/a.jpg",
            "http://localhost/a.jpg",
            "http://192.168.1.10/a.jpg",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::1]/a.jpg",
            "file:///etc/passwd",
        ] {
            let url = reqwest::Url::parse(raw).unwrap();
            assert!(
                media_target(&url, false).is_err(),
                "expected blocked: {raw}"
            );
        }
        let public = reqwest::Url::parse("https://img.example.com/a.jpg").unwrap();
        assert!(media_target(&public, false).is_ok());
    }

    #[test]
    fn sniffs_png_and_gif_dimensions() {
        let info = sniff_image_info(SAMPLE_PNG);
        assert_eq!(info.mime, Some("image/png"));
        assert_eq!(info.width, Some(2));
        assert_eq!(info.height, Some(3));

        let gif = b"GIF89a\x20\x01\xf0\x00";
        let ginfo = sniff_image_info(gif);
        assert_eq!(ginfo.mime, Some("image/gif"));
        assert_eq!(ginfo.width, Some(288));
        assert_eq!(ginfo.height, Some(240));
    }

    #[tokio::test]
    async fn downloads_and_deduplicates_blob_locally() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let _ = socket.read(&mut buf).await;
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                SAMPLE_PNG.len()
            );
            socket.write_all(header.as_bytes()).await.unwrap();
            socket.write_all(SAMPLE_PNG).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let localizer = MediaLocalizer::new(dir.path().to_path_buf(), MediaConfig::default())
            .unwrap()
            .with_loopback_allowed();
        let url = format!("http://{addr}/img.png");

        let (map, stats) = localizer
            .localize_batch(&[url.clone(), url.clone()], &HashMap::new())
            .await;
        server.await.unwrap();

        assert_eq!(stats.downloaded, 1);
        assert_eq!(stats.failed, 0);
        let item = map.get(&url).unwrap();
        assert_eq!(item.mime_type, "image/png");
        assert_eq!(item.width, Some(2));
        assert_eq!(item.height, Some(3));
        assert!(item.file_path.exists());
        assert_eq!(std::fs::read(&item.file_path).unwrap(), SAMPLE_PNG);
    }

    #[tokio::test]
    async fn classifies_4xx_as_permanent_media_failure() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let _ = socket.read(&mut buf).await;
            socket
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let localizer = MediaLocalizer::new(dir.path().to_path_buf(), MediaConfig::default())
            .unwrap()
            .with_loopback_allowed();
        let url = format!("http://{addr}/missing.jpg");
        let (map, stats) = localizer
            .localize_batch(std::slice::from_ref(&url), &HashMap::new())
            .await;
        server.await.unwrap();

        assert!(map.is_empty());
        assert_eq!(stats.failed, 1);
        assert_eq!(stats.failures.len(), 1);
        let failure = &stats.failures[0];
        assert_eq!(failure.url, url);
        assert!(failure.permanent);
        assert_eq!(failure.cooldown_secs, PERMANENT_MEDIA_FAILURE_COOLDOWN_SECS);
        assert!(failure.error.contains("404"));
    }
}
