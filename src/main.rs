mod birdseye;
mod cli;
mod config;
mod frigate;
mod scheduler;
mod state;
mod storage;
mod uploader;

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chrono::{Local, TimeZone, Utc};
use clap::Parser;
use rayon::prelude::*;
use tracing::{debug, error, info, warn};
use tracing_subscriber::EnvFilter;

use crate::birdseye::{compose_birdseye, BirdseyeTileInput};
use crate::cli::Cli;
use crate::config::{BirdseyeSchedule, BirdseyeSource, Config};
use crate::frigate::{CapturedFrame, FetchOutcome, FrameKind, FrigateClient};
use crate::scheduler::{
    birdseye_state_key, build_tick_plan, is_birdseye_state_key, resolve_camera_list, BirdseyePlan,
    TickPlan,
};
use crate::state::{acquire_lock, ensure_private_dir, touch_heartbeat, State};
use crate::storage::{count_queued_files, relative_snapshot_path, write_atomic_to_queue};
use crate::uploader::{run_rclone_move, should_upload};

#[derive(Default)]
struct WorkerPool {
    pool: Option<(usize, rayon::ThreadPool)>,
}

impl WorkerPool {
    fn get_or_rebuild(&mut self, max_workers: usize) -> Result<&rayon::ThreadPool> {
        let desired = max_workers.max(1);
        let needs_build = self.pool.as_ref().is_none_or(|(size, _)| *size != desired);

        if needs_build {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(desired)
                .build()
                .context("failed to build worker thread pool")?;
            self.pool = Some((desired, pool));
        }

        Ok(&self.pool.as_ref().expect("worker pool initialized").1)
    }
}

struct TickOutcome {
    had_errors: bool,
}

struct FetchBatch {
    frames: BTreeMap<(String, i64), CapturedFrame>,
    skipped_offline: BTreeSet<(String, i64)>,
    had_errors: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    init_tracing(cli.verbose);

    if let Err(err) = run(cli) {
        error!(error = %format!("{err:#}"), "fatal error");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn init_tracing(verbose: bool) {
    let default_level = if verbose { "debug" } else { "info" };
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_level));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .init();
}

fn run(cli: Cli) -> Result<()> {
    let require_remote = !cli.no_upload && !cli.dry_run && !cli.status;
    let mut cfg = Config::load(&cli.config, require_remote)?;

    if cli.status {
        return print_status(&cfg);
    }

    if cli.once || cli.dry_run {
        let mut pool = WorkerPool::default();
        let outcome = run_tick(&cfg, &cli, &mut pool)?;

        if outcome.had_errors {
            anyhow::bail!("tick completed with errors");
        }

        return Ok(());
    }

    let shutdown = Arc::new(AtomicBool::new(false));
    {
        let shutdown_flag = Arc::clone(&shutdown);
        ctrlc::set_handler(move || {
            shutdown_flag.store(true, Ordering::SeqCst);
        })
        .context("failed to install signal handler")?;
    }

    let mut pool = WorkerPool::default();
    let mut first_tick = true;

    info!(
        config = %cli.config.display(),
        layout = ?cfg.storage.layout,
        default_interval = %humantime::format_duration(cfg.cameras.default_interval),
        birdseye_enabled = cfg.birdseye.enabled,
        "starting frigate-chronicle daemon"
    );

    while !shutdown.load(Ordering::SeqCst) {
        if first_tick {
            first_tick = false;
        } else {
            match Config::load(&cli.config, require_remote) {
                Ok(reloaded) => {
                    cfg = reloaded;
                }
                Err(err) => {
                    warn!(error = %format!("{err:#}"), "failed to reload config; keeping previous valid config");
                }
            }
        }

        if let Err(err) = touch_heartbeat(&cfg.storage.state_dir) {
            warn!(error = %format!("{err:#}"), "failed to update heartbeat");
        }

        if let Err(err) = run_tick(&cfg, &cli, &mut pool) {
            error!(error = %format!("{err:#}"), "tick failed");
        }

        if let Err(err) = touch_heartbeat(&cfg.storage.state_dir) {
            warn!(error = %format!("{err:#}"), "failed to update heartbeat");
        }

        sleep_until_next_minute(&shutdown, cfg.daemon.tick_offset_secs);
    }

    info!("shutdown signal received; exiting cleanly");
    Ok(())
}

fn sleep_until_next_minute(shutdown: &AtomicBool, offset_secs: u64) {
    let now_ms = Utc::now().timestamp_millis();
    let offset_ms = (offset_secs as i64) * 1000;
    let this_minute_ms = now_ms.div_euclid(60_000) * 60_000 + offset_ms;
    let target_ms = if this_minute_ms > now_ms {
        this_minute_ms
    } else {
        this_minute_ms + 60_000
    };
    let wait_ms = (target_ms - now_ms).max(1) as u64;
    let deadline = Instant::now() + Duration::from_millis(wait_ms);

    while !shutdown.load(Ordering::SeqCst) {
        let now = Instant::now();

        if now >= deadline {
            break;
        }

        let remaining = deadline - now;
        thread::sleep(remaining.min(Duration::from_millis(500)));
    }
}

fn format_local_epoch(epoch: i64) -> String {
    Local
        .timestamp_opt(epoch, 0)
        .single()
        .map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|| epoch.to_string())
}

fn build_frigate_client(cfg: &Config) -> FrigateClient {
    FrigateClient::new(
        &cfg.frigate.url,
        cfg.frigate.timeout,
        cfg.frigate.retries,
        cfg.frigate.retry_delay,
    )
}

fn print_status(cfg: &Config) -> Result<()> {
    let state = State::load(&cfg.storage.state_dir)?;
    let queue_count = count_queued_files(&cfg.storage.queue_dir);

    let client = build_frigate_client(cfg);
    let camera_fps = client.fetch_camera_fps().unwrap_or_default();

    let discovered = if cfg.cameras.auto_discover {
        match client.discover_cameras() {
            Ok(cams) => cams,
            Err(err) => {
                warn!(error = %format!("{err:#}"), "could not reach Frigate API; showing state only");
                state
                    .last_slot
                    .keys()
                    .chain(state.last_skipped_slot.keys())
                    .filter(|k| !is_birdseye_state_key(k))
                    .cloned()
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect()
            }
        }
    } else {
        Vec::new()
    };

    let active_cameras = resolve_camera_list(&discovered, cfg);

    println!("Frigate URL:      {}", cfg.frigate.url);
    println!("Storage layout:   {:?}", cfg.storage.layout);
    println!("Queue dir:        {} ({queue_count} pending file(s))", cfg.storage.queue_dir.display());
    println!("State dir:        {}", cfg.storage.state_dir.display());
    println!(
        "Last upload:      {}",
        state
            .last_upload
            .map(format_local_epoch)
            .unwrap_or_else(|| "never".to_string())
    );
    println!();
    println!("{:<20} {:<10} {:<10} LAST SLOT", "TARGET", "INTERVAL", "STATUS");
    println!("{}", "-".repeat(66));
    for cam in &active_cameras {
        let interval = humantime::format_duration(cfg.interval_for_camera(cam)).to_string();
        let status = match camera_fps.get(cam) {
            Some(&fps) if fps > 0.0 => format!("{fps:.1} fps"),
            Some(_) => "OFFLINE".to_string(),
            None => "-".to_string(),
        };
        let last = state
            .last_slot
            .get(cam)
            .copied()
            .map(format_local_epoch)
            .unwrap_or_else(|| "never".to_string());
        println!("{cam:<20} {interval:<10} {status:<10} {last}");
    }
    if cfg.birdseye.enabled {
        let bkey = birdseye_state_key(&cfg.birdseye.name);
        let interval = match cfg.birdseye.interval {
            BirdseyeSchedule::Duration(d) => humantime::format_duration(d).to_string(),
            BirdseyeSchedule::Any => "any".to_string(),
            BirdseyeSchedule::All => "all".to_string(),
        };
        let last = state
            .last_slot
            .get(&bkey)
            .copied()
            .map(format_local_epoch)
            .unwrap_or_else(|| "never".to_string());
        println!(
            "{:<20} {:<10} {:<10} {}",
            format!("{} (birdseye)", cfg.birdseye.name),
            interval,
            "-",
            last
        );
    }

    Ok(())
}

fn discover_active_cameras(cfg: &Config, client: &FrigateClient) -> Result<Vec<String>> {
    let discovered = if cfg.cameras.auto_discover {
        client.discover_cameras()?
    } else {
        Vec::new()
    };
    let active_cameras = resolve_camera_list(&discovered, cfg);

    if active_cameras.is_empty() {
        anyhow::bail!("no active Frigate cameras found");
    }

    Ok(active_cameras)
}

fn run_tick(cfg: &Config, cli: &Cli, worker_pool: &mut WorkerPool) -> Result<TickOutcome> {
    let _lock = if cli.dry_run {
        None
    } else {
        match acquire_lock(&cfg.storage.state_dir)? {
            Some(guard) => Some(guard),
            None => {
                warn!("previous capture run still holds lock; skipping this tick");
                return Ok(TickOutcome { had_errors: false });
            }
        }
    };

    if !cli.dry_run {
        ensure_private_dir(&cfg.storage.queue_dir)?;
        ensure_private_dir(&State::tmp_dir(&cfg.storage.state_dir))?;
    }

    let mut state = State::load(&cfg.storage.state_dir)?;
    let client = build_frigate_client(cfg);
    let now_epoch = Utc::now().timestamp();

    if cli.dry_run {
        let active_cameras = discover_active_cameras(cfg, &client)?;
        let plan = build_tick_plan(now_epoch, &active_cameras, cfg, &state, cli.force);
        log_dry_run(cfg, &plan, &state, cli, now_epoch);
        return Ok(TickOutcome { had_errors: false });
    }

    let mut had_errors = match run_capture_phase(cfg, cli, &client, worker_pool, now_epoch, &mut state) {
        Ok(capture_errors) => capture_errors,
        Err(err) => {
            error!(error = %format!("{err:#}"), "capture phase failed; will still attempt to upload queued files");
            true
        }
    };

    if maybe_upload_queue(cfg, cli, now_epoch, &mut state)? {
        had_errors = true;
    }

    Ok(TickOutcome { had_errors })
}

fn run_capture_phase(
    cfg: &Config,
    cli: &Cli,
    client: &FrigateClient,
    worker_pool: &mut WorkerPool,
    now_epoch: i64,
    state: &mut State,
) -> Result<bool> {
    let active_cameras = discover_active_cameras(cfg, client)?;
    let plan = build_tick_plan(now_epoch, &active_cameras, cfg, state, cli.force);

    if !plan.has_work() {
        debug!("no captures due this tick");
        return Ok(false);
    }

    let pool = worker_pool.get_or_rebuild(cfg.frigate.max_workers)?;
    let batch = fetch_planned_frames(cfg, client, pool, &plan);
    let tmp_dir = State::tmp_dir(&cfg.storage.state_dir);
    let cache_enabled = cfg.birdseye.enabled && cfg.birdseye.source == BirdseyeSource::Cached;

    let mut had_errors = batch.had_errors;
    let (archive_dirty, archive_errors) = archive_frames(
        cfg,
        &plan,
        &batch,
        &tmp_dir,
        cache_enabled,
        state,
    );
    let mut state_dirty = archive_dirty;
    had_errors |= archive_errors;

    if let Some(birdseye_plan) = &plan.birdseye {
        let (birdseye_dirty, birdseye_errors) = compose_and_queue_birdseye(
            cfg,
            birdseye_plan,
            &plan.archive_targets,
            &batch,
            &tmp_dir,
            state,
        );
        state_dirty |= birdseye_dirty;
        had_errors |= birdseye_errors;
    }

    if state_dirty {
        state.save(&cfg.storage.state_dir)?;
    }

    Ok(had_errors)
}

fn fetch_planned_frames(
    cfg: &Config,
    client: &FrigateClient,
    pool: &rayon::ThreadPool,
    plan: &TickPlan,
) -> FetchBatch {
    let camera_fps = if cfg.frigate.skip_offline {
        match client.fetch_camera_fps() {
            Ok(map) => map,
            Err(err) => {
                warn!(error = %format!("{err:#}"), "failed to fetch /api/stats; proceeding without offline FPS check");
                BTreeMap::new()
            }
        }
    } else {
        BTreeMap::new()
    };

    let fetch_keys: Vec<(String, i64)> = plan.fetches.keys().cloned().collect();
    info!(
        archive_count = plan.archive_targets.len(),
        birdseye = plan.birdseye.is_some(),
        fetch_count = fetch_keys.len(),
        "starting capture tick"
    );

    let results: Vec<((String, i64), Result<FetchOutcome>)> = pool.install(|| {
        fetch_keys
            .into_par_iter()
            .map(|(cam, slot)| {
                let fps = camera_fps.get(&cam).copied();
                let res = client.fetch_snapshot(
                    &cam,
                    slot,
                    cfg.frigate.latest_quality,
                    fps,
                    cfg.frigate.skip_offline,
                );
                ((cam, slot), res)
            })
            .collect()
    });

    let mut batch = FetchBatch {
        frames: BTreeMap::new(),
        skipped_offline: BTreeSet::new(),
        had_errors: false,
    };

    for ((cam, slot), res) in results {
        match res {
            Ok(FetchOutcome::Captured(frame)) => {
                batch.frames.insert((cam, slot), frame);
            }
            Ok(FetchOutcome::SkippedOffline) => {
                batch.skipped_offline.insert((cam, slot));
            }
            Err(err) => {
                error!(camera = %cam, slot, error = %format!("{err:#}"), "failed to capture camera");
                batch.had_errors = true;
            }
        }
    }

    batch
}

fn archive_frames(
    cfg: &Config,
    plan: &TickPlan,
    batch: &FetchBatch,
    tmp_dir: &Path,
    cache_enabled: bool,
    state: &mut State,
) -> (bool, bool) {
    let mut state_dirty = false;
    let mut had_errors = false;

    for (cam, slot) in &plan.archive_targets {
        let key = (cam.clone(), *slot);

        if batch.skipped_offline.contains(&key) {
            state.last_skipped_slot.insert(cam.clone(), *slot);
            state_dirty = true;
            continue;
        }

        let Some(frame) = batch.frames.get(&key) else {
            continue;
        };
        let rel_path = relative_snapshot_path(cfg.storage.layout, cam, frame.captured_at);

        match write_atomic_to_queue(&cfg.storage.queue_dir, tmp_dir, &rel_path, &frame.bytes) {
            Ok(_) => {
                let kind_label = match frame.kind {
                    FrameKind::Recording => "recording",
                    FrameKind::LiveFallback => "live-fallback",
                };
                info!(camera = %cam, kind = kind_label, path = %rel_path.display(), "queued snapshot");
                state.last_slot.insert(cam.clone(), *slot);
                state.last_skipped_slot.remove(cam);
                state_dirty = true;

                if cache_enabled
                    && let Err(err) = state.save_cached_frame(
                        &cfg.storage.state_dir,
                        cam,
                        &frame.bytes,
                        frame.captured_at,
                        frame.kind == FrameKind::LiveFallback,
                    )
                {
                    warn!(camera = %cam, error = %format!("{err:#}"), "failed to update local frame cache");
                }
            }
            Err(err) => {
                error!(camera = %cam, error = %format!("{err:#}"), "failed to queue snapshot");
                had_errors = true;
            }
        }
    }

    (state_dirty, had_errors)
}

fn resolve_birdseye_tile<'a>(
    cam: &str,
    birdseye_plan: &BirdseyePlan,
    archive_targets: &BTreeMap<String, i64>,
    fetched_frames: &'a BTreeMap<(String, i64), CapturedFrame>,
    state_dir: &Path,
    state: &State,
) -> BirdseyeTileInput<'a> {
    let slot = birdseye_plan.slot_epoch;

    if let Some(frame) = fetched_frames.get(&(cam.to_string(), slot)) {
        return BirdseyeTileInput {
            camera: cam.to_string(),
            image_bytes: Some(Cow::Borrowed(frame.bytes.as_slice())),
            captured_at: Some(frame.captured_at),
            tag: (frame.kind == FrameKind::LiveFallback).then_some("LIVE"),
        };
    }

    if birdseye_plan.source == BirdseyeSource::Cached {
        if let Some(archive_slot) = archive_targets.get(cam)
            && let Some(frame) = fetched_frames.get(&(cam.to_string(), *archive_slot))
        {
            return BirdseyeTileInput {
                camera: cam.to_string(),
                image_bytes: Some(Cow::Borrowed(frame.bytes.as_slice())),
                captured_at: Some(frame.captured_at),
                tag: Some(if frame.kind == FrameKind::LiveFallback {
                    "LIVE/CACHED"
                } else {
                    "CACHED"
                }),
            };
        }

        if let Some((bytes, meta)) = state.load_cached_frame(state_dir, cam) {
            return BirdseyeTileInput {
                camera: cam.to_string(),
                image_bytes: Some(Cow::Owned(bytes)),
                captured_at: Some(meta.captured_at),
                tag: Some(if meta.is_fallback {
                    "LIVE/CACHED"
                } else {
                    "CACHED"
                }),
            };
        }
    }

    BirdseyeTileInput {
        camera: cam.to_string(),
        image_bytes: None,
        captured_at: None,
        tag: None,
    }
}

fn compose_and_queue_birdseye(
    cfg: &Config,
    birdseye_plan: &BirdseyePlan,
    archive_targets: &BTreeMap<String, i64>,
    batch: &FetchBatch,
    tmp_dir: &Path,
    state: &mut State,
) -> (bool, bool) {
    let mut state_dirty = false;

    if birdseye_plan.source == BirdseyeSource::Cached {
        for cam in &birdseye_plan.cameras {
            if !archive_targets.contains_key(cam)
                && let Some(frame) = batch.frames.get(&(cam.clone(), birdseye_plan.slot_epoch))
            {
                if let Err(err) = state.save_cached_frame(
                    &cfg.storage.state_dir,
                    cam,
                    &frame.bytes,
                    frame.captured_at,
                    frame.kind == FrameKind::LiveFallback,
                ) {
                    warn!(camera = %cam, error = %format!("{err:#}"), "failed to seed local frame cache");
                } else {
                    state_dirty = true;
                }
            }
        }
    }

    let tiles: Vec<BirdseyeTileInput<'_>> = birdseye_plan
        .cameras
        .iter()
        .map(|cam| {
            resolve_birdseye_tile(
                cam,
                birdseye_plan,
                archive_targets,
                &batch.frames,
                &cfg.storage.state_dir,
                state,
            )
        })
        .collect();

    let available_tiles = tiles.iter().filter(|t| t.image_bytes.is_some()).count();
    let bkey = birdseye_state_key(&birdseye_plan.name);

    if available_tiles == 0 {
        let all_offline = birdseye_plan.cameras.iter().all(|cam| {
            if batch.skipped_offline.contains(&(cam.clone(), birdseye_plan.slot_epoch)) {
                return true;
            }

            if birdseye_plan.source == BirdseyeSource::Cached
                && let Some(&archive_slot) = archive_targets.get(cam)
            {
                return batch.skipped_offline.contains(&(cam.clone(), archive_slot));
            }

            false
        });

        if all_offline {
            warn!(
                birdseye = %birdseye_plan.name,
                "skipping birdseye: all cameras are offline"
            );
            state
                .last_skipped_slot
                .insert(bkey, birdseye_plan.slot_epoch);
            return (true, false);
        }

        error!(
            birdseye = %birdseye_plan.name,
            "skipping birdseye: no camera frames available"
        );
        return (state_dirty, true);
    }

    match compose_birdseye(&tiles, &cfg.birdseye) {
        Ok(composed) => {
            let rel_path = relative_snapshot_path(
                cfg.storage.layout,
                &birdseye_plan.name,
                birdseye_plan.slot_epoch,
            );

            match write_atomic_to_queue(&cfg.storage.queue_dir, tmp_dir, &rel_path, &composed.jpeg) {
                Ok(_) => {
                    info!(
                        birdseye = %birdseye_plan.name,
                        tiles = composed.decoded_tiles,
                        total_slots = tiles.len(),
                        path = %rel_path.display(),
                        "queued birdseye"
                    );
                    state.last_slot.insert(bkey.clone(), birdseye_plan.slot_epoch);
                    state.last_skipped_slot.remove(&bkey);
                    (true, false)
                }
                Err(err) => {
                    error!(error = %format!("{err:#}"), "failed to queue birdseye");
                    (state_dirty, true)
                }
            }
        }
        Err(err) => {
            error!(error = %format!("{err:#}"), "failed to compose birdseye");
            (state_dirty, true)
        }
    }
}

fn maybe_upload_queue(
    cfg: &Config,
    cli: &Cli,
    now_epoch: i64,
    state: &mut State,
) -> Result<bool> {
    let queue_count = count_queued_files(&cfg.storage.queue_dir);
    let force_upload = cli.once || cli.force;
    if cfg.rclone.enabled
        && !cli.no_upload
        && should_upload(
            queue_count,
            now_epoch,
            state.last_upload,
            cfg.rclone.upload_interval,
            force_upload,
        )
    {
        match run_rclone_move(&cfg.storage.queue_dir, &cfg.rclone) {
            Ok(()) => {
                state.last_upload = Some(Utc::now().timestamp());
                state.save(&cfg.storage.state_dir)?;
            }
            Err(err) => {
                warn!(error = %format!("{err:#}"), "NAS sync failed");
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn log_dry_run(cfg: &Config, plan: &TickPlan, state: &State, cli: &Cli, now_epoch: i64) {
    info!(
        effective_now = %format_local_epoch(plan.effective_now),
        due_archives = plan.archive_targets.len(),
        due_birdseye = plan.birdseye.is_some(),
        deduplicated_fetches = plan.fetches.len(),
        "dry-run plan"
    );
    for (cam, slot) in &plan.archive_targets {
        let rel = relative_snapshot_path(cfg.storage.layout, cam, *slot);
        info!(camera = %cam, slot = %format_local_epoch(*slot), dest = %rel.display(), "would archive");
    }
    if let Some(b) = &plan.birdseye {
        let rel = relative_snapshot_path(cfg.storage.layout, &b.name, b.slot_epoch);
        let (cols, rows) = birdseye::auto_grid(b.cameras.len(), cfg.birdseye.columns);
        info!(
            birdseye = %b.name,
            source = ?b.source,
            grid = %format!("{cols}x{rows}"),
            cameras = ?b.cameras,
            dest = %rel.display(),
            "would compose birdseye"
        );
    }
    let queue_count = count_queued_files(&cfg.storage.queue_dir);
    let would_upload = cfg.rclone.enabled
        && !cli.no_upload
        && should_upload(
            queue_count + plan.archive_targets.len() + usize::from(plan.birdseye.is_some()),
            now_epoch,
            state.last_upload,
            cfg.rclone.upload_interval,
            cli.once || cli.force,
        );
    if would_upload {
        if cfg.rclone.remote.is_empty() {
            warn!("rclone.enabled = true but rclone.remote is empty; non-dry-run execution will fail validation");
        } else {
            info!(
                remote = %format!("{}:{}", cfg.rclone.remote, cfg.rclone.dest),
                "would run rclone move"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_birdseye_tile_handles_fresh_archive_and_disk_cache() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = State::default();
        state
            .save_cached_frame(dir.path(), "disk_cam", b"disk-bytes", 500, false)
            .unwrap();

        let mut fetched = BTreeMap::new();
        fetched.insert(
            ("fresh_cam".to_string(), 900),
            CapturedFrame {
                bytes: b"fresh-bytes".to_vec(),
                captured_at: 900,
                kind: FrameKind::LiveFallback,
            },
        );
        fetched.insert(
            ("archive_cam".to_string(), 840),
            CapturedFrame {
                bytes: b"archive-bytes".to_vec(),
                captured_at: 840,
                kind: FrameKind::Recording,
            },
        );

        let mut archive_targets = BTreeMap::new();
        archive_targets.insert("archive_cam".to_string(), 840);

        let plan = BirdseyePlan {
            name: "birdseye".to_string(),
            slot_epoch: 900,
            cameras: vec![
                "fresh_cam".to_string(),
                "archive_cam".to_string(),
                "disk_cam".to_string(),
            ],
            source: BirdseyeSource::Cached,
        };

        let fresh = resolve_birdseye_tile("fresh_cam", &plan, &archive_targets, &fetched, dir.path(), &state);
        assert_eq!(fresh.image_bytes.as_deref(), Some(b"fresh-bytes".as_slice()));
        assert_eq!(fresh.tag, Some("LIVE"));

        let archived = resolve_birdseye_tile("archive_cam", &plan, &archive_targets, &fetched, dir.path(), &state);
        assert_eq!(archived.image_bytes.as_deref(), Some(b"archive-bytes".as_slice()));
        assert_eq!(archived.tag, Some("CACHED"));

        let from_disk = resolve_birdseye_tile("disk_cam", &plan, &archive_targets, &fetched, dir.path(), &state);
        assert_eq!(from_disk.image_bytes.as_deref(), Some(b"disk-bytes".as_slice()));
        assert_eq!(from_disk.captured_at, Some(500));
        assert_eq!(from_disk.tag, Some("CACHED"));
    }

    #[test]
    fn compose_and_queue_birdseye_treats_misaligned_cached_offline_cameras_as_offline() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.storage.queue_dir = dir.path().join("queue");
        cfg.storage.state_dir = dir.path().join("state");
        cfg.birdseye.source = BirdseyeSource::Cached;

        let plan = BirdseyePlan {
            name: "birdseye".to_string(),
            slot_epoch: 900,
            cameras: vec!["cam_7m".to_string()],
            source: BirdseyeSource::Cached,
        };
        let mut archive_targets = BTreeMap::new();
        archive_targets.insert("cam_7m".to_string(), 840);

        let mut skipped_offline = BTreeSet::new();
        skipped_offline.insert(("cam_7m".to_string(), 840));
        let batch = FetchBatch {
            frames: BTreeMap::new(),
            skipped_offline,
            had_errors: false,
        };

        let mut state = State::default();
        let tmp_dir = State::tmp_dir(&cfg.storage.state_dir);
        let (dirty, had_errors) = compose_and_queue_birdseye(
            &cfg,
            &plan,
            &archive_targets,
            &batch,
            &tmp_dir,
            &mut state,
        );

        assert!(dirty);
        assert!(!had_errors);
        assert_eq!(
            state
                .last_skipped_slot
                .get(&birdseye_state_key("birdseye")),
            Some(&900)
        );
    }
}
