use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::{de, Deserialize, Deserializer};

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub frigate: FrigateConfig,
    pub storage: StorageConfig,
    pub rclone: RcloneConfig,
    pub cameras: CamerasConfig,
    pub birdseye: BirdseyeConfig,
    pub daemon: DaemonConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FrigateConfig {
    pub url: String,
    #[serde(with = "humantime_serde")]
    pub recording_delay: Duration,
    pub latest_quality: u8,
    #[serde(with = "humantime_serde")]
    pub timeout: Duration,
    pub retries: usize,
    #[serde(with = "humantime_serde")]
    pub retry_delay: Duration,
    pub max_workers: usize,
    pub skip_offline: bool,
}

impl Default for FrigateConfig {
    fn default() -> Self {
        Self {
            url: "http://127.0.0.1:5000".to_string(),
            recording_delay: Duration::from_secs(60),
            latest_quality: 90,
            timeout: Duration::from_secs(20),
            retries: 2,
            retry_delay: Duration::from_secs(2),
            max_workers: 6,
            skip_offline: true,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StorageLayout {
    #[default]
    DateFirst,
    CameraFirst,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StorageConfig {
    pub layout: StorageLayout,
    pub queue_dir: PathBuf,
    pub state_dir: PathBuf,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            layout: StorageLayout::DateFirst,
            queue_dir: PathBuf::from("queue"),
            state_dir: PathBuf::from("state"),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RcloneConfig {
    pub enabled: bool,
    pub config: PathBuf,
    pub remote: String,
    pub dest: String,
    #[serde(with = "humantime_serde")]
    pub upload_interval: Duration,
    pub transfers: u32,
    pub retries: u32,
    pub low_level_retries: u32,
    #[serde(with = "humantime_serde")]
    pub contimeout: Duration,
    #[serde(with = "humantime_serde")]
    pub timeout: Duration,
    pub extra_args: Vec<String>,
}

impl Default for RcloneConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            config: PathBuf::from("rclone.conf"),
            remote: String::new(),
            dest: String::new(),
            upload_interval: Duration::from_secs(0),
            transfers: 4,
            retries: 3,
            low_level_retries: 10,
            contimeout: Duration::from_secs(10),
            timeout: Duration::from_secs(60),
            extra_args: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CamerasConfig {
    #[serde(with = "humantime_serde")]
    pub default_interval: Duration,
    pub auto_discover: bool,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub order: Vec<String>,
    #[serde(deserialize_with = "deserialize_duration_map")]
    pub intervals: BTreeMap<String, Duration>,
}

impl Default for CamerasConfig {
    fn default() -> Self {
        Self {
            default_interval: Duration::from_secs(15 * 60),
            auto_discover: true,
            include: Vec::new(),
            exclude: Vec::new(),
            order: Vec::new(),
            intervals: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BirdseyeSchedule {
    Duration(Duration),
    Any,
    All,
}

impl Default for BirdseyeSchedule {
    fn default() -> Self {
        Self::Duration(Duration::from_secs(15 * 60))
    }
}

impl<'de> Deserialize<'de> for BirdseyeSchedule {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        let trimmed = raw.trim();
        match trimmed.to_ascii_lowercase().as_str() {
            "any" => Ok(Self::Any),
            "all" => Ok(Self::All),
            _ => humantime::parse_duration(trimmed)
                .map(Self::Duration)
                .map_err(|err| {
                    de::Error::custom(format!(
                        "invalid birdseye interval '{raw}': expected 'any', 'all', or a duration like '15m' ({err})"
                    ))
                }),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BirdseyeSource {
    #[default]
    Fresh,
    Cached,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LabelPosition {
    TopLeft,
    TopCenter,
    TopRight,
    #[default]
    BottomLeft,
    BottomCenter,
    BottomRight,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BirdseyeConfig {
    pub enabled: bool,
    pub name: String,
    pub interval: BirdseyeSchedule,
    pub source: BirdseyeSource,
    pub cameras: Vec<String>,
    pub columns: u32,
    pub tile_width: u32,
    pub tile_height: u32,
    pub gap: u32,
    pub jpeg_quality: u8,
    pub label: bool,
    pub label_position: LabelPosition,
    pub offline_placeholder: bool,
}

impl Default for BirdseyeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            name: "birdseye".to_string(),
            interval: BirdseyeSchedule::default(),
            source: BirdseyeSource::Fresh,
            cameras: Vec::new(),
            columns: 0,
            tile_width: 1280,
            tile_height: 720,
            gap: 4,
            jpeg_quality: 88,
            label: true,
            label_position: LabelPosition::default(),
            offline_placeholder: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DaemonConfig {
    pub tick_offset_secs: u64,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            tick_offset_secs: 5,
        }
    }
}

fn deserialize_duration_map<'de, D>(
    deserializer: D,
) -> std::result::Result<BTreeMap<String, Duration>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw: BTreeMap<String, String> = BTreeMap::deserialize(deserializer)?;
    let mut out = BTreeMap::new();
    for (name, value) in raw {
        let dur = humantime::parse_duration(value.trim()).map_err(|err| {
            de::Error::custom(format!(
                "invalid interval '{value}' for camera '{name}': {err}"
            ))
        })?;
        out.insert(name, dur);
    }
    Ok(out)
}

pub(crate) fn is_valid_path_segment(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.bytes().any(|b| {
            b.is_ascii_control()
                || b.is_ascii_whitespace()
                || matches!(b, b'/' | b'\\' | b'?' | b'#' | b'%')
        })
}

impl Config {
    pub fn load(path: &Path, require_rclone_remote: bool) -> Result<Self> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("failed to read config file {}", path.display()))?;
        let mut cfg: Config = toml::from_str(&content)
            .with_context(|| format!("failed to parse TOML config {}", path.display()))?;

        cfg.apply_env_overrides();

        let base_dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        cfg.resolve_paths(base_dir);
        cfg.normalize();
        cfg.validate(require_rclone_remote)?;

        Ok(cfg)
    }

    pub fn interval_for_camera(&self, camera: &str) -> Duration {
        self.cameras
            .intervals
            .get(camera)
            .copied()
            .unwrap_or(self.cameras.default_interval)
    }

    fn apply_env_overrides(&mut self) {
        if let Ok(val) = std::env::var("FRIGATE_URL")
            && !val.trim().is_empty()
        {
            self.frigate.url = val.trim().to_string();
        }

        if let Ok(val) = std::env::var("RCLONE_CONFIG")
            && !val.trim().is_empty()
        {
            self.rclone.config = PathBuf::from(val.trim());
        }

        if let Ok(val) = std::env::var("RCLONE_REMOTE")
            && !val.trim().is_empty()
        {
            self.rclone.remote = val.trim().to_string();
        }

        if let Ok(val) = std::env::var("RCLONE_DEST")
            && !val.trim().is_empty()
        {
            self.rclone.dest = val.trim().to_string();
        }

        if let Ok(val) = std::env::var("STORAGE_QUEUE_DIR")
            && !val.trim().is_empty()
        {
            self.storage.queue_dir = PathBuf::from(val.trim());
        }

        if let Ok(val) = std::env::var("STORAGE_STATE_DIR")
            && !val.trim().is_empty()
        {
            self.storage.state_dir = PathBuf::from(val.trim());
        }
    }

    fn resolve_paths(&mut self, base_dir: &Path) {
        if self.storage.queue_dir.is_relative() {
            self.storage.queue_dir = base_dir.join(&self.storage.queue_dir);
        }
        if self.storage.state_dir.is_relative() {
            self.storage.state_dir = base_dir.join(&self.storage.state_dir);
        }
        if self.rclone.config.is_relative() {
            self.rclone.config = base_dir.join(&self.rclone.config);
        }
    }

    fn normalize(&mut self) {
        self.frigate.url = self.frigate.url.trim_end_matches('/').to_string();
        self.rclone.remote = self.rclone.remote.trim_end_matches(':').to_string();
        self.rclone.dest = self.rclone.dest.trim_matches('/').to_string();
        self.birdseye.name = self.birdseye.name.trim().to_string();
    }

    fn validate(&self, require_rclone_remote: bool) -> Result<()> {
        if self.frigate.url.is_empty() {
            bail!("frigate.url must not be empty");
        }
        if !(1..=100).contains(&self.frigate.latest_quality) {
            bail!(
                "frigate.latest_quality must be in 1..=100 (got {})",
                self.frigate.latest_quality
            );
        }
        if self.frigate.timeout.is_zero() {
            bail!("frigate.timeout must be > 0");
        }
        if self.frigate.max_workers == 0 {
            bail!("frigate.max_workers must be >= 1");
        }

        if i64::try_from(self.frigate.recording_delay.as_secs()).is_err() {
            bail!("frigate.recording_delay exceeds supported range");
        }

        if i64::try_from(self.cameras.default_interval.as_secs()).is_err() {
            bail!("cameras.default_interval exceeds supported range");
        }

        if self.cameras.default_interval < Duration::from_secs(10) {
            bail!(
                "cameras.default_interval must be >= 10s (got {})",
                humantime::format_duration(self.cameras.default_interval)
            );
        }

        for (cam, dur) in &self.cameras.intervals {
            if i64::try_from(dur.as_secs()).is_err() {
                bail!("cameras.intervals.{cam} exceeds supported range");
            }

            if *dur < Duration::from_secs(10) {
                bail!(
                    "cameras.intervals.{cam} must be >= 10s (got {})",
                    humantime::format_duration(*dur)
                );
            }
        }
        if !self.cameras.auto_discover && self.cameras.include.is_empty() {
            bail!("cameras.include must not be empty when cameras.auto_discover = false");
        }
        for cam in &self.cameras.include {
            if !is_valid_path_segment(cam) {
                bail!("cameras.include contains invalid camera name '{cam}'");
            }
        }
        if self.birdseye.enabled {
            if !is_valid_path_segment(&self.birdseye.name) {
                bail!(
                    "birdseye.name must be a valid single path segment (got '{}')",
                    self.birdseye.name
                );
            }

            if let BirdseyeSchedule::Duration(dur) = self.birdseye.interval {
                if i64::try_from(dur.as_secs()).is_err() {
                    bail!("birdseye.interval exceeds supported range");
                }

                if dur < Duration::from_secs(10) {
                    bail!(
                        "birdseye.interval must be >= 10s (got {})",
                        humantime::format_duration(dur)
                    );
                }
            }

            if self.birdseye.tile_width < 64
                || self.birdseye.tile_height < 64
                || self.birdseye.tile_width > 8192
                || self.birdseye.tile_height > 8192
            {
                bail!("birdseye.tile_width and tile_height must be in 64..=8192");
            }

            if self.birdseye.gap > 512 {
                bail!("birdseye.gap must be <= 512 (got {})", self.birdseye.gap);
            }

            if !(1..=100).contains(&self.birdseye.jpeg_quality) {
                bail!(
                    "birdseye.jpeg_quality must be in 1..=100 (got {})",
                    self.birdseye.jpeg_quality
                );
            }
        }

        if i64::try_from(self.rclone.upload_interval.as_secs()).is_err() {
            bail!("rclone.upload_interval exceeds supported range");
        }

        if self.rclone.enabled && self.rclone.transfers == 0 {
            bail!("rclone.transfers must be >= 1 when rclone.enabled = true");
        }
        if require_rclone_remote && self.rclone.enabled && self.rclone.remote.is_empty() {
            bail!("rclone.remote must not be empty when rclone.enabled = true");
        }
        if self.daemon.tick_offset_secs >= 60 {
            bail!(
                "daemon.tick_offset_secs must be < 60 (got {})",
                self.daemon.tick_offset_secs
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn parses_birdseye_schedule_variants() {
        let toml_str = r#"
[birdseye]
interval = "any"
"#;
        let cfg: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.birdseye.interval, BirdseyeSchedule::Any);

        let toml_str = r#"
[birdseye]
interval = "ALL"
"#;
        let cfg: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.birdseye.interval, BirdseyeSchedule::All);

        let toml_str = r#"
[birdseye]
interval = "30m"
"#;
        let cfg: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(
            cfg.birdseye.interval,
            BirdseyeSchedule::Duration(Duration::from_secs(1800))
        );
    }

    #[test]
    fn parses_birdseye_label_positions() {
        let default_cfg: Config = toml::from_str("").unwrap();
        assert_eq!(default_cfg.birdseye.label_position, LabelPosition::BottomLeft);

        let cases = [
            ("top_left", LabelPosition::TopLeft),
            ("top_center", LabelPosition::TopCenter),
            ("top_right", LabelPosition::TopRight),
            ("bottom_left", LabelPosition::BottomLeft),
            ("bottom_center", LabelPosition::BottomCenter),
            ("bottom_right", LabelPosition::BottomRight),
        ];
        for (raw, expected) in cases {
            let toml_str = format!("[birdseye]\nlabel_position = \"{raw}\"\n");
            let cfg: Config = toml::from_str(&toml_str).unwrap();
            assert_eq!(cfg.birdseye.label_position, expected);
        }

        let invalid = "[birdseye]\nlabel_position = \"middle\"\n";
        assert!(toml::from_str::<Config>(invalid).is_err());
    }

    #[test]
    fn rejects_unknown_fields() {
        let toml_str = r#"
[frigate]
bogus_key = true
"#;
        let err = toml::from_str::<Config>(toml_str).unwrap_err();
        assert!(err.to_string().contains("unknown field"));
    }

    #[test]
    fn resolves_relative_paths_against_config_dir() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.toml");
        let mut f = fs::File::create(&cfg_path).unwrap();
        writeln!(
            f,
            r#"
[storage]
queue_dir = "custom_queue"
state_dir = "custom_state"

[rclone]
remote = "myremote"
config = "my_rclone.conf"
"#
        )
        .unwrap();

        let cfg = Config::load(&cfg_path, true).unwrap();
        assert_eq!(cfg.storage.queue_dir, dir.path().join("custom_queue"));
        assert_eq!(cfg.storage.state_dir, dir.path().join("custom_state"));
        assert_eq!(cfg.rclone.config, dir.path().join("my_rclone.conf"));
    }

    #[test]
    fn rejects_too_short_interval() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(
            f,
            r#"
[cameras]
default_interval = "5s"
"#
        )
        .unwrap();

        let err = Config::load(f.path(), false).unwrap_err();
        assert!(err.to_string().contains(">= 10s"));
    }

    #[test]
    fn example_config_parses_and_validates() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("config.example.toml");
        Config::load(&path, true).unwrap();
    }

    #[test]
    fn rejects_zero_rclone_transfers_and_invalid_include_segment() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(
            f,
            r#"
[rclone]
enabled = true
remote = "myremote"
transfers = 0
"#
        )
        .unwrap();
        let err = Config::load(f.path(), true).unwrap_err();
        assert!(err.to_string().contains("transfers"));

        let mut f2 = NamedTempFile::new().unwrap();
        writeln!(
            f2,
            r#"
[cameras]
auto_discover = false
include = ["front", "../escape"]
"#
        )
        .unwrap();
        let err = Config::load(f2.path(), false).unwrap_err();
        assert!(err.to_string().contains("invalid camera name"));
    }

    #[test]
    fn validates_path_segment_characters() {
        assert!(is_valid_path_segment("front_yard-1"));
        assert!(is_valid_path_segment("cam.01"));

        for invalid in ["", ".", "..", "a/b", "a\\b", "cam?x=1", "cam#frag", "cam%20", "bad cam", "bad\ncam"] {
            assert!(
                !is_valid_path_segment(invalid),
                "expected '{invalid}' to be rejected"
            );
        }
    }

    #[test]
    fn rejects_oversized_birdseye_dimensions() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(
            f,
            r#"
[birdseye]
tile_width = 9000
"#
        )
        .unwrap();
        let err = Config::load(f.path(), false).unwrap_err();
        assert!(err.to_string().contains("64..=8192"));

        let mut f2 = NamedTempFile::new().unwrap();
        writeln!(
            f2,
            r#"
[birdseye]
gap = 600
"#
        )
        .unwrap();
        let err = Config::load(f2.path(), false).unwrap_err();
        assert!(err.to_string().contains("gap"));
    }
}
