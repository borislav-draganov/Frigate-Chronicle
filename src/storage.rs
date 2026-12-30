use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use chrono::{Local, TimeZone};

use crate::config::StorageLayout;
use crate::state::{ensure_private_dir, write_private_file};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn relative_snapshot_path(layout: StorageLayout, name: &str, timestamp_epoch: i64) -> PathBuf {
    let dt = Local
        .timestamp_opt(timestamp_epoch, 0)
        .single()
        .unwrap_or_else(Local::now);

    let year_month = dt.format("%Y-%m").to_string();
    let day = dt.format("%Y-%m-%d").to_string();
    let filename = format!("{name}_{}.jpg", dt.format("%Y-%m-%d_%H-%M-%S"));

    match layout {
        StorageLayout::DateFirst => PathBuf::from(year_month).join(day).join(name).join(filename),
        StorageLayout::CameraFirst => PathBuf::from(name).join(year_month).join(day).join(filename),
    }
}

pub fn write_atomic_to_queue(
    queue_dir: &Path,
    state_tmp_dir: &Path,
    rel_path: &Path,
    bytes: &[u8],
) -> Result<PathBuf> {
    ensure_private_dir(state_tmp_dir)?;
    let dest = queue_dir.join(rel_path);
    if let Some(parent) = dest.parent() {
        ensure_private_dir(parent)?;
    }

    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_file = state_tmp_dir.join(format!("{}-{seq}.tmp", std::process::id()));
    write_private_file(&tmp_file, bytes, false)?;

    match fs::rename(&tmp_file, &dest) {
        Ok(()) => Ok(dest),
        Err(err) => {
            let _ = fs::remove_file(&tmp_file);

            // Handle cross-device rename (EXDEV) by writing a .part file beside dest and renaming
            if err.kind() == std::io::ErrorKind::CrossesDevices {
                let mut part_name = dest.file_name().unwrap_or_default().to_os_string();
                part_name.push(".part");
                let part_path = dest.with_file_name(part_name);
                write_private_file(&part_path, bytes, false)?;

                if let Err(rename_err) = fs::rename(&part_path, &dest) {
                    let _ = fs::remove_file(&part_path);
                    return Err(rename_err).with_context(|| {
                        format!(
                            "failed to finalize {} from {}",
                            dest.display(),
                            part_path.display()
                        )
                    });
                }

                Ok(dest)
            } else {
                Err(err).with_context(|| {
                    format!(
                        "failed to move staged file {} into {}",
                        tmp_file.display(),
                        dest.display()
                    )
                })
            }
        }
    }
}

pub fn count_queued_files(queue_dir: &Path) -> usize {
    if !queue_dir.exists() {
        return 0;
    }
    let mut count = 0usize;
    let mut stack = vec![queue_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file() {
                let is_part = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|ext| ext == "part");
                if !is_part {
                    count += 1;
                }
            }
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    #[test]
    fn builds_date_first_and_camera_first_paths() {
        let naive = NaiveDate::from_ymd_opt(2026, 12, 29)
            .unwrap()
            .and_hms_opt(14, 15, 0)
            .unwrap();
        let dt = Local.from_local_datetime(&naive).earliest().unwrap();
        let epoch = dt.timestamp();

        assert_eq!(
            relative_snapshot_path(StorageLayout::DateFirst, "yard", epoch),
            PathBuf::from("2026-12/2026-12-29/yard/yard_2026-12-29_14-15-00.jpg")
        );
        assert_eq!(
            relative_snapshot_path(StorageLayout::CameraFirst, "birdseye", epoch),
            PathBuf::from("birdseye/2026-12/2026-12-29/birdseye_2026-12-29_14-15-00.jpg")
        );
    }

    #[test]
    fn atomic_write_and_queue_count() {
        let dir = tempfile::tempdir().unwrap();
        let queue_dir = dir.path().join("queue");
        let tmp_dir = dir.path().join("tmp");
        let rel = PathBuf::from("2026-12/2026-12-29/yard/yard_2026-12-29_14-15-00.jpg");

        let written = write_atomic_to_queue(&queue_dir, &tmp_dir, &rel, b"test-jpeg").unwrap();
        assert!(written.exists());
        assert_eq!(count_queued_files(&queue_dir), 1);

        // .part files are ignored by count_queued_files
        fs::write(queue_dir.join("ignored.part"), b"partial").unwrap();
        assert_eq!(count_queued_files(&queue_dir), 1);
    }

    #[test]
    fn atomic_write_overwrites_cleanly_without_leftover_temps() {
        let dir = tempfile::tempdir().unwrap();
        let queue_dir = dir.path().join("queue");
        let tmp_dir = dir.path().join("tmp");
        let rel = PathBuf::from("2026-12/2026-12-29/yard/yard_2026-12-29_14-15-00.jpg");

        write_atomic_to_queue(&queue_dir, &tmp_dir, &rel, b"first").unwrap();
        let written = write_atomic_to_queue(&queue_dir, &tmp_dir, &rel, b"second").unwrap();

        assert_eq!(fs::read(&written).unwrap(), b"second");
        assert_eq!(fs::read_dir(&tmp_dir).unwrap().count(), 0);
        assert_eq!(count_queued_files(&queue_dir), 1);
    }
}
