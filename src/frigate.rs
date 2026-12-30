use std::collections::BTreeMap;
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
        // Reuse ring (already pulled by rustls-platform-verifier) to avoid compiling aws-lc-sys alongside it
        #[allow(deprecated)]
        let crypto = std::sync::Arc::new(rustls::crypto::ring::default_provider());
        let tls = ureq::tls::TlsConfig::builder()
            .provider(ureq::tls::TlsProvider::Rustls)
            .root_certs(ureq::tls::RootCerts::PlatformVerifier)
            .unversioned_rustls_crypto_provider(crypto)
            .build();
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_resolve(Some(timeout.min(Duration::from_secs(10))))
            .timeout_connect(Some(timeout.min(Duration::from_secs(10))))
            .timeout_recv_response(Some(timeout))
            .timeout_recv_body(Some(timeout))
            .timeout_send_request(Some(timeout))
            .timeout_send_body(Some(timeout))
            .tls_config(tls)
            .build()
            .into();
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
                    match response
                        .into_body()
                        .with_config()
                        .limit(MAX_RESPONSE_BYTES)
                        .read_to_vec()
                    {
                        Ok(buf) if !buf.is_empty() => return Ok(buf),
                        Ok(_) => {
                            last_err = Some(anyhow::anyhow!("empty response body from {url}"));
                        }
                        Err(err) => {
                            let retryable = should_retry_ureq_error(&err);
                            last_err = Some(anyhow::anyhow!(
                                "failed reading response body from {url}: {err}"
                            ));

                            if !retryable {
                                break;
                            }
                        }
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
        ureq::Error::StatusCode(code) => should_retry_status(*code),
        ureq::Error::Timeout(_)
        | ureq::Error::Io(_)
        | ureq::Error::ConnectionFailed
        | ureq::Error::HostNotFound
        | ureq::Error::BodyStalled => true,
        _ => false,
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

    fn spawn_mock_server(
        responses: Vec<(&'static str, &'static str, Vec<u8>)>,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>, thread::JoinHandle<()>) {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let reqs_clone = Arc::clone(&requests);

        let handle = thread::spawn(move || {
            for (status, content_type, body) in responses {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                reader.read_line(&mut request_line).unwrap();
                let path = request_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("")
                    .to_string();
                reqs_clone.lock().unwrap().push(path);

                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" || line == "\n" {
                        break;
                    }
                }

                let mut writer = stream;
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                writer.write_all(header.as_bytes()).unwrap();
                writer.write_all(&body).unwrap();
                writer.flush().unwrap();
            }
        });

        (format!("http://{addr}"), requests, handle)
    }

    #[test]
    fn fetch_snapshot_returns_recording_on_200_jpeg() {
        let jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        let (url, reqs, handle) = spawn_mock_server(vec![("200 OK", "image/jpeg", jpeg.clone())]);
        let client = FrigateClient::new(&url, Duration::from_secs(5), 0, Duration::ZERO);

        let outcome = client
            .fetch_snapshot("yard", 1800, 90, Some(5.0), true)
            .unwrap();
        handle.join().unwrap();

        assert_eq!(reqs.lock().unwrap().as_slice(), ["/api/yard/recordings/1800/snapshot.jpg"]);

        match outcome {
            FetchOutcome::Captured(frame) => {
                assert_eq!(frame.kind, FrameKind::Recording);
                assert_eq!(frame.captured_at, 1800);
                assert_eq!(frame.bytes, jpeg);
            }
            FetchOutcome::SkippedOffline => panic!("expected recording frame"),
        }
    }

    #[test]
    fn fetch_snapshot_falls_back_to_latest_when_online() {
        let live_jpeg = vec![0xFF, 0xD8, 0xFF, 0xE1, 0x00, 0x20];
        let (url, reqs, handle) = spawn_mock_server(vec![
            ("404 Not Found", "text/plain", b"missing".to_vec()),
            ("200 OK", "image/jpeg", live_jpeg.clone()),
        ]);
        let client = FrigateClient::new(&url, Duration::from_secs(5), 2, Duration::ZERO);

        let outcome = client
            .fetch_snapshot("yard", 1800, 85, Some(5.0), true)
            .unwrap();
        handle.join().unwrap();

        assert_eq!(
            reqs.lock().unwrap().as_slice(),
            [
                "/api/yard/recordings/1800/snapshot.jpg",
                "/api/yard/latest.jpg?quality=85"
            ]
        );

        match outcome {
            FetchOutcome::Captured(frame) => {
                assert_eq!(frame.kind, FrameKind::LiveFallback);
                assert_eq!(frame.bytes, live_jpeg);
            }
            FetchOutcome::SkippedOffline => panic!("expected live fallback frame"),
        }
    }

    #[test]
    fn fetch_snapshot_skips_offline_without_hitting_latest() {
        let (url, reqs, handle) = spawn_mock_server(vec![(
            "404 Not Found",
            "text/plain",
            b"missing".to_vec(),
        )]);
        let client = FrigateClient::new(&url, Duration::from_secs(5), 2, Duration::ZERO);

        let outcome = client
            .fetch_snapshot("yard", 1800, 90, Some(0.0), true)
            .unwrap();
        handle.join().unwrap();

        assert_eq!(
            reqs.lock().unwrap().as_slice(),
            ["/api/yard/recordings/1800/snapshot.jpg"]
        );
        assert!(matches!(outcome, FetchOutcome::SkippedOffline));
    }

    #[test]
    fn retries_500_but_not_404_and_rejects_non_jpeg() {
        let jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0];
        let (url, reqs, handle) = spawn_mock_server(vec![
            ("500 Internal Server Error", "text/plain", b"oops".to_vec()),
            ("200 OK", "image/jpeg", jpeg.clone()),
        ]);
        let client = FrigateClient::new(&url, Duration::from_secs(5), 2, Duration::ZERO);
        let body = client.fetch_jpeg(&format!("{url}/test.jpg")).unwrap();
        handle.join().unwrap();
        assert_eq!(body, jpeg);
        assert_eq!(reqs.lock().unwrap().len(), 2);

        let (url2, reqs2, handle2) = spawn_mock_server(vec![(
            "404 Not Found",
            "text/plain",
            b"not found".to_vec(),
        )]);
        let client2 = FrigateClient::new(&url2, Duration::from_secs(5), 2, Duration::ZERO);
        assert!(client2.fetch_jpeg(&format!("{url2}/missing.jpg")).is_err());
        handle2.join().unwrap();
        assert_eq!(reqs2.lock().unwrap().len(), 1);

        let (url3, _reqs3, handle3) = spawn_mock_server(vec![(
            "200 OK",
            "text/html",
            b"<html>not a jpeg</html>".to_vec(),
        )]);
        let client3 = FrigateClient::new(&url3, Duration::from_secs(5), 0, Duration::ZERO);
        assert!(client3.fetch_jpeg(&format!("{url3}/html.jpg")).is_err());
        handle3.join().unwrap();
    }
}
