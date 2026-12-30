use std::path::Path;
use std::process::Command;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use tracing::{info, warn};

use crate::config::RcloneConfig;

pub fn format_rclone_duration(dur: Duration) -> String {
    if dur.subsec_nanos() == 0 {
        format!("{}s", dur.as_secs())
    } else {
        format!("{}ms", dur.as_millis())
    }
}

pub fn should_upload(
    queue_count: usize,
    now_epoch: i64,
    last_upload: Option<i64>,
    upload_interval: Duration,
    force_upload: bool,
) -> bool {
    if queue_count == 0 {
        return false;
    }
    if force_upload || upload_interval.is_zero() {
        return true;
    }
    match last_upload {
        None => true,
        Some(last) => now_epoch.saturating_sub(last) >= upload_interval.as_secs() as i64,
    }
}

pub fn run_rclone_move(queue_dir: &Path, cfg: &RcloneConfig) -> Result<()> {
    let remote_target = if cfg.dest.is_empty() {
        format!("{}:", cfg.remote)
    } else {
        format!("{}:{}", cfg.remote, cfg.dest)
    };

    let mut cmd = Command::new("rclone");
    cmd.arg("move")
        .arg(queue_dir)
        .arg(&remote_target)
        .arg("--config")
        .arg(&cfg.config)
        .arg("--exclude")
        .arg("*.part")
        .arg("--delete-empty-src-dirs")
        .arg("--transfers")
        .arg(cfg.transfers.to_string())
        .arg("--retries")
        .arg(cfg.retries.to_string())
        .arg("--low-level-retries")
        .arg(cfg.low_level_retries.to_string())
        .arg("--contimeout")
        .arg(format_rclone_duration(cfg.contimeout))
        .arg("--timeout")
        .arg(format_rclone_duration(cfg.timeout))
        .arg("--log-level")
        .arg("INFO");

    for arg in &cfg.extra_args {
        cmd.arg(arg);
    }

    info!(target = %remote_target, "starting rclone move");
    let output = cmd
        .output()
        .context("failed to execute rclone (is rclone installed and on PATH?)")?;

    let success = output.status.success();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    for line in stdout.lines() {
        if !line.trim().is_empty() {
            info!(rclone = %line);
        }
    }
    for line in stderr.lines() {
        if !line.trim().is_empty() {
            if success {
                info!(rclone = %line);
            } else {
                warn!(rclone = %line);
            }
        }
    }

    if !success {
        bail!(
            "rclone move failed with exit status {} (queued files kept in {})",
            output.status,
            queue_dir.display()
        );
    }

    info!("NAS sync complete");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_interval_logic() {
        assert!(!should_upload(0, 1000, None, Duration::from_secs(0), true));
        assert!(should_upload(1, 1000, None, Duration::from_secs(300), false));
        assert!(should_upload(1, 1000, Some(999), Duration::from_secs(0), false));
        assert!(!should_upload(1, 1000, Some(900), Duration::from_secs(300), false));
        assert!(should_upload(1, 1200, Some(900), Duration::from_secs(300), false));
        assert!(should_upload(1, 1000, Some(999), Duration::from_secs(300), true));
    }

    #[test]
    fn formats_rclone_durations_without_spaces() {
        assert_eq!(format_rclone_duration(Duration::from_secs(10)), "10s");
        assert_eq!(format_rclone_duration(Duration::from_secs(90)), "90s");
        assert_eq!(format_rclone_duration(Duration::from_secs(3600)), "3600s");
        assert_eq!(format_rclone_duration(Duration::from_millis(500)), "500ms");
    }
}
