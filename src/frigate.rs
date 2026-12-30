use std::collections::BTreeMap;
use std::io::Read;
use std::thread;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use chrono::Utc;
use serde::Deserialize;
use tracing::{debug, warn};

const MAX_RESPONSE_BYTES: u64 = 50 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameKind {
    Recording,
    LiveFallback,
}

#[derive(Debug, Clone)]
pub struct CapturedFrame {
    pub bytes: Vec<u8>,
    pub captured_at: i64,
    pub kind: FrameKind,
}

#[derive(Debug, Clone)]
pub enum FetchOutcome {
    Captured(CapturedFrame),
    SkippedOffline,
}

#[derive(Debug, Deserialize)]
struct FrigateApiConfig {
    #[serde(default)]
    cameras: BTreeMap<String, FrigateCameraEntry>,
}

#[derive(Debug, Deserialize)]
struct FrigateCameraEntry {
    #[serde(default = "default_true")]
    enabled: bool,
}

#[derive(Debug, Deserialize)]
struct FrigateApiStats {
    #[serde(default)]
    cameras: BTreeMap<String, FrigateCameraStats>,
}

#[derive(Debug, Deserialize)]
struct FrigateCameraStats {
    #[serde(default)]
    camera_fps: f64,
}

fn default_true() -> bool {
    true
}

pub struct FrigateClient {
    base_url: String,
    agent: ureq::Agent,
    retries: usize,
    retry_delay: Duration,
}

impl FrigateClient {
    pub fn new(base_url: &str, timeout: Duration, retries: usize, retry_delay: Duration) -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(timeout.min(Duration::from_secs(10)))
            .timeout_read(timeout)
            .timeout_write(timeout)
            .build();
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            agent,
            retries,
            retry_delay,
        }
    }

    pub fn discover_cameras(&self) -> Result<Vec<String>> {
        let url = format!("{}/api/config", self.base_url);
        let body = self
            .get_bytes_with_retries(&url)
            .with_context(|| format!("failed to query Frigate config at {url}"))?;
        let parsed: FrigateApiConfig =
            serde_json::from_slice(&body).context("failed to parse Frigate /api/config JSON")?;

        let cameras: Vec<String> = parsed
            .cameras
            .into_iter()
            .filter_map(|(name, entry)| entry.enabled.then_some(name))
            .collect();

        Ok(cameras)
    }

    pub fn fetch_camera_fps(&self) -> Result<BTreeMap<String, f64>> {
        let url = format!("{}/api/stats", self.base_url);
        let body = self
            .get_bytes_with_retries(&url)
            .with_context(|| format!("failed to query Frigate stats at {url}"))?;
        let parsed: FrigateApiStats =
            serde_json::from_slice(&body).context("failed to parse Frigate /api/stats JSON")?;

        Ok(parsed
            .cameras
            .into_iter()
            .map(|(name, stats)| (name, stats.camera_fps))
            .collect())
    }

    pub fn fetch_snapshot(
        &self,
        camera: &str,
        slot_epoch: i64,
        latest_quality: u8,
        camera_fps: Option<f64>,
        skip_offline: bool,
    ) -> Result<FetchOutcome> {
        let recording_url = format!(
            "{}/api/{}/recordings/{}/snapshot.jpg",
            self.base_url, camera, slot_epoch
        );
        match self.fetch_jpeg(&recording_url) {
            Ok(bytes) => {
                debug!(camera, slot_epoch, bytes = bytes.len(), "fetched recording snapshot");
                return Ok(FetchOutcome::Captured(CapturedFrame {
                    bytes,
                    captured_at: slot_epoch,
                    kind: FrameKind::Recording,
                }));
            }
            Err(err) => {
                if skip_offline && camera_fps.is_some_and(|fps| fps <= 0.0) {
                    warn!(
                        camera,
                        slot_epoch,
                        "camera is offline (camera_fps = 0) and no recording exists at slot; skipping"
                    );
                    return Ok(FetchOutcome::SkippedOffline);
                }
                warn!(
                    camera,
                    slot_epoch,
                    error = %err,
                    "recording snapshot unavailable; falling back to latest.jpg"
                );
            }
        }

        let fallback_url = format!(
            "{}/api/{}/latest.jpg?quality={}",
            self.base_url, camera, latest_quality
        );
        let bytes = self
            .fetch_jpeg(&fallback_url)
            .with_context(|| format!("both recording and latest fallback failed for camera '{camera}'"))?;
        let captured_at = Utc::now().timestamp();
        debug!(camera, captured_at, bytes = bytes.len(), "fetched latest.jpg fallback");

        Ok(FetchOutcome::Captured(CapturedFrame {
            bytes,
            captured_at,
            kind: FrameKind::LiveFallback,
        }))
    }

    fn fetch_jpeg(&self, url: &str) -> Result<Vec<u8>> {
        let bytes = self.get_bytes_with_retries(url)?;
        if !is_valid_jpeg(&bytes) {
            bail!(
                "response from {url} is not a valid JPEG ({} bytes)",
                bytes.len()
            );
        }
        Ok(bytes)
    }

    fn get_bytes_with_retries(&self, url: &str) -> Result<Vec<u8>> {
        let attempts = self.retries.saturating_add(1);
        let mut last_err = None;

        for attempt in 1..=attempts {
            match self.agent.get(url).call() {
                Ok(response) => {
                    let mut buf = Vec::new();
                    response
                        .into_reader()
                        .take(MAX_RESPONSE_BYTES)
                        .read_to_end(&mut buf)
                        .with_context(|| format!("failed reading response body from {url}"))?;
                    if buf.is_empty() {
                        last_err = Some(anyhow::anyhow!("empty response body from {url}"));
                    } else {
                        return Ok(buf);
                    }
                }
                Err(err) => {
                    let retryable = should_retry_ureq_error(&err);
                    last_err = Some(anyhow::anyhow!("{err}"));
                    if !retryable {
                        break;
                    }
                }
            }

            if attempt < attempts && !self.retry_delay.is_zero() {
                thread::sleep(self.retry_delay);
            }
        }

        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("request failed for {url}")))
    }
}

fn should_retry_status(status: u16) -> bool {
    status == 429 || status >= 500
}

fn should_retry_ureq_error(err: &ureq::Error) -> bool {
    match err {
        ureq::Error::Transport(_) => true,
        ureq::Error::Status(code, _) => should_retry_status(*code),
    }
}

pub fn is_valid_jpeg(bytes: &[u8]) -> bool {
    bytes.len() >= 4 && bytes[0] == 0xFF && bytes[1] == 0xD8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jpeg_magic_validation() {
        assert!(is_valid_jpeg(&[0xFF, 0xD8, 0xFF, 0xE0]));
        assert!(!is_valid_jpeg(&[0xFF, 0xD8]));
        assert!(!is_valid_jpeg(b"<html>error</html>"));
        assert!(!is_valid_jpeg(&[]));
    }

    #[test]
    fn parses_frigate_config_and_filters_disabled_cameras() {
        let json = r#"{
            "cameras": {
                "yard": {"enabled": true},
                "attic": {"enabled": false},
                "front": {}
            }
        }"#;
        let parsed: FrigateApiConfig = serde_json::from_str(json).unwrap();
        let active: Vec<String> = parsed
            .cameras
            .into_iter()
            .filter_map(|(name, e)| e.enabled.then_some(name))
            .collect();
        assert_eq!(active, vec!["front", "yard"]);
    }

    #[test]
    fn parses_frigate_stats_camera_fps() {
        let json = r#"{
            "cameras": {
                "yard": {"camera_fps": 5.1},
                "offline_cam": {"camera_fps": 0.0},
                "unknown_cam": {}
            }
        }"#;
        let parsed: FrigateApiStats = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.cameras["yard"].camera_fps, 5.1);
        assert_eq!(parsed.cameras["offline_cam"].camera_fps, 0.0);
        assert_eq!(parsed.cameras["unknown_cam"].camera_fps, 0.0);
    }

    #[test]
    fn retry_status_classification() {
        assert!(!should_retry_status(400));
        assert!(!should_retry_status(401));
        assert!(!should_retry_status(403));
        assert!(!should_retry_status(404));
        assert!(should_retry_status(429));
        assert!(should_retry_status(500));
        assert!(should_retry_status(502));
        assert!(should_retry_status(503));
    }
}
