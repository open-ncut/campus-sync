use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

pub const DEFAULT_JWT_SECRET: &str = "open-campus-dev-secret-change-in-production";
pub const DEFAULT_CONFIG_FILE: &str = "sources.toml";

/// Built-in metadata for known Campus Cat (校园喵) schools, verified from `/api/v1/school`.
#[derive(Debug, Clone, Copy)]
pub struct BuiltinSchool {
    pub key: &'static str,
    pub school_id: u64,
    pub name: &'static str,
    pub aliases: &'static str,
    pub logo_url: &'static str,
}

pub const BUILTIN_XYM_SCHOOLS: &[BuiltinSchool] = &[
    BuiltinSchool {
        key: "ncut-xym",
        school_id: 3,
        name: "北方工业大学",
        aliases: "北方工大 / NCUT",
        logo_url: "https://img.xiaoyuancat.com/image/dece4294-9712-4b36-a174-864fbf334c3c.jpg",
    },
    BuiltinSchool {
        key: "bjut-xym",
        school_id: 1,
        name: "北京工业大学",
        aliases: "北工大 / BJUT",
        logo_url: "https://img.xiaoyuancat.com/image/2024/3/czxmd557706g6sa7uy9zv.png",
    },
    BuiltinSchool {
        key: "blcu-xym",
        school_id: 2,
        name: "北京语言大学",
        aliases: "北语 / BLCU",
        logo_url: "https://img.xiaoyuancat.com/image/477abbbe-236e-4ff5-838e-97d11bbe204b.png",
    },
    BuiltinSchool {
        key: "cugb-xym",
        school_id: 4,
        name: "中国地质大学（北京）",
        aliases: "地大 / CUGB",
        logo_url: "https://img.xiaoyuancat.com/image/9b4b9db1-0981-447f-aa6a-8c1f0dde8f2b.jpg",
    },
    BuiltinSchool {
        key: "bfsu-xym",
        school_id: 5,
        name: "北京外国语大学",
        aliases: "北外 / BFSU",
        logo_url: "https://img.xiaoyuancat.com/image/32e1b97b-0b72-4633-8569-0f82f705c658.jpg",
    },
    BuiltinSchool {
        key: "bjfu-xym",
        school_id: 6,
        name: "北京林业大学",
        aliases: "北林 / BJFU",
        logo_url: "https://img.xiaoyuancat.com/image/4f6a4078-9565-4373-88a1-262713524e6e.png",
    },
    BuiltinSchool {
        key: "hebut-xym",
        school_id: 7,
        name: "河北工业大学",
        aliases: "河工大 / HEBUT",
        logo_url: "https://img.xiaoyuancat.com/image/13290029-821d-43ca-9901-d7e097f914e5.jpg",
    },
    BuiltinSchool {
        key: "ruc-xym",
        school_id: 9,
        name: "中国人民大学",
        aliases: "人大 / RUC",
        logo_url: "https://img.xiaoyuancat.com/image/9bc6a306-b8d7-4d5f-90a8-8358cbfae71a.jpg",
    },
    BuiltinSchool {
        key: "bjtu-xym",
        school_id: 10,
        name: "北京交通大学",
        aliases: "北交大 / BJTU",
        logo_url: "https://img.xiaoyuancat.com/image/10adfaef-c574-47f6-9e62-915bb8caff82.jpg",
    },
    BuiltinSchool {
        key: "buaa-xym",
        school_id: 11,
        name: "北京航空航天大学",
        aliases: "北航 / BUAA",
        logo_url: "https://img.xiaoyuancat.com/image/3b3f7a31-6860-4e8e-8b81-3a3fb1d6c85c.jpg",
    },
    BuiltinSchool {
        key: "ustb-xym",
        school_id: 12,
        name: "北京科技大学",
        aliases: "北科大 / USTB",
        logo_url: "https://img.xiaoyuancat.com/image/d75b551d-f63e-40e3-a6d4-373f606cb0eb.jpg",
    },
    BuiltinSchool {
        key: "cnu-xym",
        school_id: 13,
        name: "首都师范大学",
        aliases: "首师大 / CNU",
        logo_url: "https://img.xiaoyuancat.com/image/0647460c-a2d1-4d03-b6dd-025c8ada48ae.jpg",
    },
    BuiltinSchool {
        key: "bnu-xym",
        school_id: 14,
        name: "北京师范大学",
        aliases: "北师大 / BNU",
        logo_url: "https://img.xiaoyuancat.com/image/7a73564b-d4bd-45fd-b457-28d83ca429e1.jpg",
    },
    BuiltinSchool {
        key: "bupt-xym",
        school_id: 15,
        name: "北京邮电大学",
        aliases: "北邮 / BUPT",
        logo_url: "https://img.xiaoyuancat.com/image/53c3b476-332b-4816-a6f8-95355ea843c4.jpg",
    },
    BuiltinSchool {
        key: "cumtb-xym",
        school_id: 16,
        name: "中国矿业大学（北京）",
        aliases: "矿大 / CUMTB",
        logo_url: "https://img.xiaoyuancat.com/image/1035bb1c-e9ab-4e97-8141-7b260b361537.jpg",
    },
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DriverKind {
    Dlxy,
    Xym,
}

impl DriverKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dlxy => "dlxy",
            Self::Xym => "xym",
        }
    }

    #[must_use]
    pub const fn label_zh(self) -> &'static str {
        match self {
            Self::Dlxy => "哆啦校圈",
            Self::Xym => "校园喵",
        }
    }
}

impl fmt::Display for DriverKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for DriverKind {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "dlxy" | "xiaoquan" => Ok(Self::Dlxy),
            "xym" | "xiaoyuancat" => Ok(Self::Xym),
            other => bail!("unsupported driver '{other}'; expected 'dlxy' or 'xym'"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageConfig {
    pub db_path: PathBuf,
    pub blob_dir: PathBuf,
    pub public_url: String,
    pub domain: String,
    pub jwt_secret: Option<String>,
    pub key_secret: Option<String>,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            db_path: PathBuf::from("../open-campus/server/data/open-campus.db"),
            blob_dir: PathBuf::from("../open-campus/server/data/blobs"),
            public_url: "http://localhost:3000".to_owned(),
            domain: "campus.local".to_owned(),
            jwt_secret: None,
            key_secret: None,
        }
    }
}

impl StorageConfig {
    /// Resolve relative `db_path` and `blob_dir` against the config file's parent directory.
    pub fn resolve_paths_relative_to(&mut self, config_dir: &Path) {
        if self.db_path.is_relative() {
            self.db_path = config_dir.join(&self.db_path);
        }
        if self.blob_dir.is_relative() {
            self.blob_dir = config_dir.join(&self.blob_dir);
        }
        self.public_url = self.public_url.trim_end_matches('/').to_owned();
    }

    #[must_use]
    pub fn effective_jwt_secret(&self) -> String {
        std::env::var("OPEN_CAMPUS_JWT_SECRET")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| self.jwt_secret.clone().filter(|v| !v.trim().is_empty()))
            .unwrap_or_else(|| DEFAULT_JWT_SECRET.to_owned())
    }

    #[must_use]
    pub fn effective_key_secret(&self) -> String {
        std::env::var("OPEN_CAMPUS_KEY_SECRET")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| self.key_secret.clone().filter(|v| !v.trim().is_empty()))
            .unwrap_or_else(|| self.effective_jwt_secret())
    }

    #[must_use]
    pub fn labeler_did(&self) -> String {
        format!("did:web:labeler.{}", self.domain)
    }

    #[must_use]
    pub fn derive_kek(&self) -> [u8; 32] {
        derive_kek_from_secret(&self.effective_key_secret())
    }
}

/// Derive the PLC key-encryption key from the site secret. This is a contract
/// with open-campus-server; both crates pin the same vector in tests.
#[must_use]
pub fn derive_kek_from_secret(secret: &str) -> [u8; 32] {
    hmac_sha256(secret.as_bytes(), b"open-campus:plc-kek:v1")
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK_SIZE: usize = 64;
    let mut key_block = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let hashed = Sha256::digest(key);
        key_block[..32].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; BLOCK_SIZE];
    let mut opad = [0x5cu8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);
    let outer_digest = outer.finalize();

    let mut out = [0u8; 32];
    out.copy_from_slice(&outer_digest);
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaConfig {
    pub download_images: bool,
    pub download_avatars: bool,
    pub max_image_bytes: usize,
    pub concurrency: usize,
    pub timeout_secs: u64,
}

impl Default for MediaConfig {
    fn default() -> Self {
        Self {
            download_images: true,
            download_avatars: true,
            max_image_bytes: 10 * 1024 * 1024,
            concurrency: 4,
            timeout_secs: 12,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncDefaults {
    pub default_interval_secs: u64,
    pub default_pages: usize,
    pub default_with_comments: bool,
    pub default_all_comment_pages: bool,
    pub rate_limit_ms: u64,
}

impl Default for SyncDefaults {
    fn default() -> Self {
        Self {
            default_interval_secs: 300,
            default_pages: 2,
            default_with_comments: true,
            default_all_comment_pages: true,
            rate_limit_ms: 400,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceConfig {
    pub driver: DriverKind,
    pub school_id: u64,
    pub school_name: String,
    pub display_name: String,
    #[serde(default)]
    pub description: String,
    pub feed_rkey: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pages: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub with_comments: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub all_comment_pages: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logo_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

const fn default_true() -> bool {
    true
}

impl SourceConfig {
    #[must_use]
    pub fn effective_interval_secs(&self, defaults: &SyncDefaults) -> u64 {
        self.interval_secs
            .unwrap_or(defaults.default_interval_secs)
            .max(30)
    }

    #[must_use]
    pub fn effective_pages(&self, defaults: &SyncDefaults) -> usize {
        self.pages.unwrap_or(defaults.default_pages).max(1)
    }

    #[must_use]
    pub fn effective_with_comments(&self, defaults: &SyncDefaults) -> bool {
        self.with_comments.unwrap_or(defaults.default_with_comments)
    }

    #[must_use]
    pub fn effective_all_comment_pages(&self, defaults: &SyncDefaults) -> bool {
        self.all_comment_pages
            .unwrap_or(defaults.default_all_comment_pages)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub storage: StorageConfig,
    pub media: MediaConfig,
    pub sync: SyncDefaults,
    pub sources: BTreeMap<String, SourceConfig>,
}

impl Default for AppConfig {
    fn default() -> Self {
        let mut sources = BTreeMap::new();

        // Default enabled & pinned: North China University of Technology (北方工业大学)
        sources.insert(
            "ncut-dlxy".to_owned(),
            SourceConfig {
                driver: DriverKind::Dlxy,
                school_id: dlxy_reader::DEFAULT_SCHOOL_ID,
                school_name: "北方工业大学".to_owned(),
                display_name: "哆啦校圈 (北方工业大学)".to_owned(),
                description: "来自哆啦校圈「北方工业大学」的实时同步内容".to_owned(),
                feed_rkey: "campus-wall".to_owned(),
                enabled: true,
                pinned: true,
                interval_secs: Some(300),
                pages: Some(2),
                with_comments: Some(true),
                all_comment_pages: Some(true),
                logo_url: None,
                token: None,
            },
        );

        for school in BUILTIN_XYM_SCHOOLS {
            let is_ncut = school.school_id == xym_reader::DEFAULT_SCHOOL_ID;
            let feed_rkey = if is_ncut {
                "xym".to_owned()
            } else {
                format!("xym-{}", school.school_id)
            };
            let display_name = if is_ncut {
                format!("校园喵 ({})", school.name)
            } else {
                format!("校园喵 · {}", school.name)
            };
            let description = format!(
                "来自校园喵「{}」（{}）的实时同步内容",
                school.name, school.aliases
            );
            sources.insert(
                school.key.to_owned(),
                SourceConfig {
                    driver: DriverKind::Xym,
                    school_id: school.school_id,
                    school_name: school.name.to_owned(),
                    display_name,
                    description,
                    feed_rkey,
                    enabled: is_ncut,
                    pinned: is_ncut,
                    interval_secs: Some(if is_ncut { 300 } else { 600 }),
                    pages: Some(2),
                    with_comments: Some(true),
                    all_comment_pages: Some(true),
                    logo_url: (!school.logo_url.is_empty()).then(|| school.logo_url.to_owned()),
                    token: None,
                },
            );
        }

        Self {
            storage: StorageConfig::default(),
            media: MediaConfig::default(),
            sync: SyncDefaults::default(),
            sources,
        }
    }
}

impl AppConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read config file {}", path.display()))?;
        let mut cfg: Self = toml::from_str(&raw)
            .with_context(|| format!("failed to parse TOML config {}", path.display()))?;
        cfg.validate()?;
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
        {
            cfg.storage.resolve_paths_relative_to(dir);
        }
        Ok(cfg)
    }

    pub fn load_raw(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read config file {}", path.display()))?;
        let cfg: Self = toml::from_str(&raw)
            .with_context(|| format!("failed to parse TOML config {}", path.display()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn save_atomic(&self, path: &Path) -> Result<()> {
        self.validate()?;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create directory {}", parent.display()))?;
        }
        let body = toml::to_string_pretty(self).context("failed to serialize config to TOML")?;
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, body)
            .with_context(|| format!("failed to write temp config {}", tmp.display()))?;
        std::fs::rename(&tmp, path)
            .with_context(|| format!("failed to replace config {}", path.display()))?;
        Ok(())
    }

    pub fn validate(&self) -> Result<()> {
        let mut seen_rkeys = HashSet::new();
        let mut seen_pairs = HashSet::new();
        for (key, src) in &self.sources {
            if key.trim().is_empty() {
                bail!("source key must not be empty");
            }
            if src.feed_rkey.trim().is_empty() {
                bail!("source '{key}' has empty feed_rkey");
            }
            if matches!(src.feed_rkey.as_str(), "all" | "local" | "hot-24h") {
                bail!("source '{key}' uses reserved feed_rkey '{}'", src.feed_rkey);
            }
            if !seen_rkeys.insert(src.feed_rkey.as_str()) {
                bail!("duplicate feed_rkey '{}' across sources", src.feed_rkey);
            }
            if !seen_pairs.insert((src.driver, src.school_id)) {
                bail!(
                    "duplicate ({}, school_id={}) pair in source '{key}'",
                    src.driver,
                    src.school_id
                );
            }
        }
        Ok(())
    }

    /// Returns enabled sources, optionally filtered by explicit source keys.
    pub fn select_sources(
        &self,
        names: &[String],
        all_enabled: bool,
    ) -> Result<Vec<(String, SourceConfig)>> {
        if !names.is_empty() {
            let mut out = Vec::with_capacity(names.len());
            for name in names {
                let Some(src) = self.sources.get(name) else {
                    bail!(
                        "unknown source '{name}'; run `campus-sync config list` to see configured sources"
                    );
                };
                out.push((name.clone(), src.clone()));
            }
            return Ok(out);
        }
        if all_enabled {
            return Ok(self
                .sources
                .iter()
                .filter(|(_, src)| src.enabled)
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect());
        }
        Ok(self
            .sources
            .iter()
            .filter(|(_, src)| src.enabled)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kek_contract_matches_open_campus_server() {
        assert_eq!(
            hex::encode(derive_kek_from_secret("test-key-secret")),
            "4a57e42f211e1a0cea7f22b4c6a7bf2695bdad3943f74dfecbc823d6a4bca870"
        );
    }

    #[test]
    fn default_config_enables_only_ncut_and_includes_15_xym_schools() {
        let cfg = AppConfig::default();
        cfg.validate().unwrap();

        let enabled: Vec<&str> = cfg
            .sources
            .iter()
            .filter(|(_, s)| s.enabled)
            .map(|(k, _)| k.as_str())
            .collect();
        assert_eq!(enabled, vec!["ncut-dlxy", "ncut-xym"]);

        assert_eq!(cfg.sources["ncut-dlxy"].school_id, 12);
        assert_eq!(cfg.sources["ncut-xym"].school_id, 3);
        assert!(cfg.sources["ncut-dlxy"].pinned);
        assert!(cfg.sources["ncut-xym"].pinned);

        let xym_count = cfg
            .sources
            .values()
            .filter(|s| s.driver == DriverKind::Xym)
            .count();
        assert_eq!(xym_count, 15);
        assert!(!cfg.sources["bupt-xym"].enabled);
        assert!(!cfg.sources["bupt-xym"].pinned);
        assert_eq!(cfg.sources["bupt-xym"].school_id, 15);
        assert_eq!(cfg.sources["bupt-xym"].feed_rkey, "xym-15");
    }

    #[test]
    fn toml_roundtrip_and_validation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sources.toml");
        let cfg = AppConfig::default();
        cfg.save_atomic(&path).unwrap();

        let reloaded = AppConfig::load(&path).unwrap();
        assert_eq!(reloaded.sources.len(), cfg.sources.len());
        assert_eq!(reloaded.sources["ncut-xym"].school_id, 3);
    }

    #[test]
    fn rejects_reserved_or_duplicate_feed_rkeys() {
        let mut cfg = AppConfig::default();
        for reserved in ["all", "local", "hot-24h"] {
            cfg.sources.get_mut("bupt-xym").unwrap().feed_rkey = reserved.to_owned();
            assert!(cfg.validate().is_err());
        }

        let mut cfg2 = AppConfig::default();
        cfg2.sources.get_mut("bupt-xym").unwrap().feed_rkey = "xym".to_owned();
        assert!(cfg2.validate().is_err());
    }
}
