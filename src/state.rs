use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedFrameMeta {
    pub captured_at: i64,
    pub is_fallback: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub last_slot: BTreeMap<String, i64>,
    #[serde(default)]
    pub last_skipped_slot: BTreeMap<String, i64>,
    #[serde(default)]
    pub last_upload: Option<i64>,
    #[serde(default)]
    pub cached_frames: BTreeMap<String, CachedFrameMeta>,
}

pub struct LockGuard {
    file: File,
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

pub fn ensure_private_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path)
        .with_context(|| format!("failed to create directory {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

pub fn set_private_file_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
}

pub(crate) fn write_private_file(path: &Path, bytes: &[u8], sync: bool) -> Result<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    let mut file = opts
        .open(path)
        .with_context(|| format!("failed to create file {}", path.display()))?;

    let write_res = file
        .write_all(bytes)
        .with_context(|| format!("failed to write file {}", path.display()));

    if let Err(err) = write_res {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(err);
    }

    if sync {
        let _ = file.sync_all();
    }

    drop(file);
    set_private_file_permissions(path);

    Ok(())
}

pub fn acquire_lock(state_dir: &Path) -> Result<Option<LockGuard>> {
    ensure_private_dir(state_dir)?;
    let lock_path = state_dir.join("capture.lock");
    let mut opts = OpenOptions::new();
    opts.create(true).read(true).write(true).truncate(false);

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    let file = opts
        .open(&lock_path)
        .with_context(|| format!("failed to open lock file {}", lock_path.display()))?;
    set_private_file_permissions(&lock_path);

    match file.try_lock() {
        Ok(()) => Ok(Some(LockGuard { file })),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(err)) => {
            Err(err).with_context(|| format!("failed to lock {}", lock_path.display()))
        }
    }
}

impl State {
    pub fn state_path(state_dir: &Path) -> PathBuf {
        state_dir.join("state.json")
    }

    pub fn tmp_dir(state_dir: &Path) -> PathBuf {
        state_dir.join("tmp")
    }

    pub fn cache_dir(state_dir: &Path) -> PathBuf {
        state_dir.join("cache")
    }

    pub fn load(state_dir: &Path) -> Result<Self> {
        let path = Self::state_path(state_dir);
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("failed to read state file {}", path.display()))?;
        let mut state: State = serde_json::from_str(&raw)
            .with_context(|| format!("failed to parse state file {}", path.display()))?;

        // Drop metadata entries with invalid names or whose backing JPEG no longer exists on disk
        let cache_dir = Self::cache_dir(state_dir);
        state.cached_frames.retain(|cam, _| {
            crate::config::is_valid_path_segment(cam)
                && cache_dir.join(format!("{cam}.jpg")).is_file()
        });

        Ok(state)
    }

    pub fn save(&self, state_dir: &Path) -> Result<()> {
        ensure_private_dir(state_dir)?;
        let path = Self::state_path(state_dir);
        let tmp_path = state_dir.join("state.json.tmp");
        let payload = serde_json::to_vec_pretty(self).context("failed to serialize state")?;

        write_private_file(&tmp_path, &payload, true)?;

        if let Err(err) = fs::rename(&tmp_path, &path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err).with_context(|| {
                format!(
                    "failed to replace state file {} with {}",
                    path.display(),
                    tmp_path.display()
                )
            });
        }

        Ok(())
    }

    pub fn save_cached_frame(
        &mut self,
        state_dir: &Path,
        camera: &str,
        bytes: &[u8],
        captured_at: i64,
        is_fallback: bool,
    ) -> Result<()> {
        let cache_dir = Self::cache_dir(state_dir);
        ensure_private_dir(&cache_dir)?;

        let dest = cache_dir.join(format!("{camera}.jpg"));
        let tmp = cache_dir.join(format!("{camera}.jpg.tmp"));
        write_private_file(&tmp, bytes, false)?;

        if let Err(err) = fs::rename(&tmp, &dest) {
            let _ = fs::remove_file(&tmp);
            return Err(err)
                .with_context(|| format!("failed to move cached frame into {}", dest.display()));
        }

        self.cached_frames.insert(
            camera.to_string(),
            CachedFrameMeta {
                captured_at,
                is_fallback,
            },
        );
        Ok(())
    }

    pub fn load_cached_frame(
        &self,
        state_dir: &Path,
        camera: &str,
    ) -> Option<(Vec<u8>, CachedFrameMeta)> {
        let meta = self.cached_frames.get(camera)?.clone();
        let path = Self::cache_dir(state_dir).join(format!("{camera}.jpg"));
        let bytes = fs::read(path).ok()?;
        Some((bytes, meta))
    }
}

pub fn touch_heartbeat(state_dir: &Path) -> Result<()> {
    ensure_private_dir(state_dir)?;
    let path = state_dir.join("heartbeat");
    let now = chrono::Utc::now().to_rfc3339();
    write_private_file(&path, now.as_bytes(), false)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_and_loads_state_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = State::default();
        state.last_slot.insert("yard".to_string(), 900);
        state.last_skipped_slot.insert("garage".to_string(), 1800);
        state.last_upload = Some(1805);

        state.save(dir.path()).unwrap();
        let loaded = State::load(dir.path()).unwrap();

        assert_eq!(loaded.last_slot.get("yard"), Some(&900));
        assert_eq!(loaded.last_skipped_slot.get("garage"), Some(&1800));
        assert_eq!(loaded.last_upload, Some(1805));
    }

    #[test]
    fn lock_blocks_concurrent_acquisition_and_releases_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let guard = acquire_lock(dir.path()).unwrap();
        assert!(guard.is_some());

        let second = acquire_lock(dir.path()).unwrap();
        assert!(second.is_none());

        drop(guard);

        let third = acquire_lock(dir.path()).unwrap();
        assert!(third.is_some());
    }

    #[test]
    fn cached_frame_roundtrip_and_prunes_missing_file_on_load() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = State::default();
        state
            .save_cached_frame(dir.path(), "yard", b"jpeg-bytes", 1234, true)
            .unwrap();
        state.save(dir.path()).unwrap();

        let loaded = State::load(dir.path()).unwrap();
        let (bytes, meta) = loaded.load_cached_frame(dir.path(), "yard").unwrap();
        assert_eq!(bytes, b"jpeg-bytes");
        assert_eq!(meta.captured_at, 1234);
        assert!(meta.is_fallback);

        fs::remove_file(State::cache_dir(dir.path()).join("yard.jpg")).unwrap();
        let reloaded = State::load(dir.path()).unwrap();
        assert!(!reloaded.cached_frames.contains_key("yard"));
    }

    #[test]
    fn touches_heartbeat_file() {
        let dir = tempfile::tempdir().unwrap();
        touch_heartbeat(dir.path()).unwrap();
        let heartbeat = fs::read_to_string(dir.path().join("heartbeat")).unwrap();
        assert!(!heartbeat.is_empty());
    }
}
