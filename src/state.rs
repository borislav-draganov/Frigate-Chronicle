use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use fs2::FileExt;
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

pub fn acquire_lock(state_dir: &Path) -> Result<Option<LockGuard>> {
    ensure_private_dir(state_dir)?;
    let lock_path = state_dir.join("capture.lock");
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("failed to open lock file {}", lock_path.display()))?;
    set_private_file_permissions(&lock_path);

    match file.try_lock_exclusive() {
        Ok(()) => Ok(Some(LockGuard { file })),
        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
        Err(err) => {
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
        let state: State = serde_json::from_str(&raw)
            .with_context(|| format!("failed to parse state file {}", path.display()))?;
        Ok(state)
    }

    pub fn save(&self, state_dir: &Path) -> Result<()> {
        ensure_private_dir(state_dir)?;
        let path = Self::state_path(state_dir);
        let tmp_path = state_dir.join("state.json.tmp");
        let payload = serde_json::to_vec_pretty(self).context("failed to serialize state")?;

        let mut file = File::create(&tmp_path)
            .with_context(|| format!("failed to create temp state file {}", tmp_path.display()))?;
        file.write_all(&payload)
            .with_context(|| format!("failed to write temp state file {}", tmp_path.display()))?;
        file.sync_all().ok();
        drop(file);
        set_private_file_permissions(&tmp_path);

        fs::rename(&tmp_path, &path).with_context(|| {
            format!(
                "failed to replace state file {} with {}",
                path.display(),
                tmp_path.display()
            )
        })?;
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
        fs::write(&tmp, bytes)
            .with_context(|| format!("failed to write cached frame {}", tmp.display()))?;
        set_private_file_permissions(&tmp);
        fs::rename(&tmp, &dest)
            .with_context(|| format!("failed to move cached frame into {}", dest.display()))?;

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
    fs::write(&path, now.as_bytes())
        .with_context(|| format!("failed to write heartbeat {}", path.display()))?;
    set_private_file_permissions(&path);
    Ok(())
}
