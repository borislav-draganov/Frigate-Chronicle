use std::collections::{BTreeMap, BTreeSet};

use tracing::warn;

use crate::config::{is_valid_path_segment, BirdseyeSchedule, BirdseyeSource, Config};
use crate::state::State;

pub const BIRDSEYE_STATE_PREFIX: &str = "__birdseye__:";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FetchPurpose {
    pub archive: bool,
    pub birdseye: bool,
}

#[derive(Debug, Clone)]
pub struct BirdseyePlan {
    pub name: String,
    pub slot_epoch: i64,
    pub cameras: Vec<String>,
    pub source: BirdseyeSource,
}

#[derive(Debug, Clone, Default)]
pub struct TickPlan {
    pub effective_now: i64,
    /// Map of (camera, slot_epoch) -> whether this fetch feeds archive and/or birdseye.
    pub fetches: BTreeMap<(String, i64), FetchPurpose>,
    /// Cameras due for individual archiving: camera -> slot_epoch.
    pub archive_targets: BTreeMap<String, i64>,
    /// Optional birdseye render plan if birdseye is due on this tick.
    pub birdseye: Option<BirdseyePlan>,
}

impl TickPlan {
    pub fn has_work(&self) -> bool {
        !self.archive_targets.is_empty() || self.birdseye.is_some()
    }
}

pub fn resolve_camera_list(discovered: &[String], config: &Config) -> Vec<String> {
    let base: Vec<String> = if config.cameras.auto_discover {
        discovered.to_vec()
    } else {
        config.cameras.include.clone()
    };

    let excluded: BTreeSet<&str> = config.cameras.exclude.iter().map(String::as_str).collect();
    let available: BTreeSet<String> = base
        .into_iter()
        .filter(|name| {
            if excluded.contains(name.as_str()) {
                return false;
            }

            if !is_valid_path_segment(name) {
                warn!(camera = %name, "ignoring camera with invalid path/URL name");
                return false;
            }

            true
        })
        .collect();

    let mut ordered = Vec::with_capacity(available.len());
    let mut seen = BTreeSet::new();

    for name in &config.cameras.order {
        if available.contains(name) && seen.insert(name.clone()) {
            ordered.push(name.clone());
        }
    }
    for name in available {
        if seen.insert(name.clone()) {
            ordered.push(name);
        }
    }

    ordered
}

pub fn resolve_birdseye_cameras(active_cameras: &[String], config: &Config) -> Vec<String> {
    if config.birdseye.cameras.is_empty() {
        return active_cameras.to_vec();
    }
    let active_set: BTreeSet<&str> = active_cameras.iter().map(String::as_str).collect();
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for cam in &config.birdseye.cameras {
        if active_set.contains(cam.as_str()) && seen.insert(cam.clone()) {
            out.push(cam.clone());
        }
    }
    out
}

pub fn compute_slot(effective_now: i64, interval_secs: i64) -> i64 {
    effective_now.div_euclid(interval_secs) * interval_secs
}

fn slot_is_due(state: &State, key: &str, slot: i64, force: bool) -> bool {
    force
        || (state.last_slot.get(key).is_none_or(|&last| slot > last)
            && state
                .last_skipped_slot
                .get(key)
                .is_none_or(|&skipped| slot > skipped))
}

pub fn build_tick_plan(
    now_epoch: i64,
    active_cameras: &[String],
    config: &Config,
    state: &State,
    force: bool,
) -> TickPlan {
    let delay_secs = config.frigate.recording_delay.as_secs() as i64;
    let effective_now = now_epoch.saturating_sub(delay_secs);

    let mut plan = TickPlan {
        effective_now,
        ..TickPlan::default()
    };

    for cam in active_cameras {
        let interval_secs = config.interval_for_camera(cam).as_secs() as i64;
        let slot = compute_slot(effective_now, interval_secs);

        if slot_is_due(state, cam, slot, force) {
            plan.archive_targets.insert(cam.clone(), slot);
            plan.fetches
                .entry((cam.clone(), slot))
                .or_default()
                .archive = true;
        }
    }

    if config.birdseye.enabled {
        let birdseye_cams = resolve_birdseye_cameras(active_cameras, config);

        if !birdseye_cams.is_empty() {
            let birdseye_key = birdseye_state_key(&config.birdseye.name);
            let birdseye_slot = match config.birdseye.interval {
                BirdseyeSchedule::Duration(dur) => {
                    let slot = compute_slot(effective_now, dur.as_secs() as i64);
                    slot_is_due(state, &birdseye_key, slot, force).then_some(slot)
                }
                BirdseyeSchedule::Any => {
                    let due_max = birdseye_cams
                        .iter()
                        .filter_map(|cam| plan.archive_targets.get(cam).copied())
                        .max();

                    if let Some(slot) = due_max {
                        slot_is_due(state, &birdseye_key, slot, force).then_some(slot)
                    } else if force {
                        let min_interval = birdseye_cams
                            .iter()
                            .map(|c| config.interval_for_camera(c).as_secs() as i64)
                            .min()
                            .unwrap_or(config.cameras.default_interval.as_secs() as i64);
                        Some(compute_slot(effective_now, min_interval))
                    } else {
                        None
                    }
                }
                BirdseyeSchedule::All => {
                    let lcm_secs = birdseye_cams.iter().try_fold(1i64, |acc, cam| {
                        let secs = config.interval_for_camera(cam).as_secs() as i64;
                        lcm_checked(acc, secs)
                    });

                    if lcm_secs.is_none() {
                        warn!(
                            birdseye = %config.birdseye.name,
                            "birdseye interval 'all' overflowed while computing LCM; skipping birdseye"
                        );
                    }

                    lcm_secs.and_then(|secs| {
                        let slot = compute_slot(effective_now, secs);
                        slot_is_due(state, &birdseye_key, slot, force).then_some(slot)
                    })
                }
            };

            if let Some(slot_epoch) = birdseye_slot {
                match config.birdseye.source {
                    BirdseyeSource::Fresh => {
                        for cam in &birdseye_cams {
                            plan.fetches
                                .entry((cam.clone(), slot_epoch))
                                .or_default()
                                .birdseye = true;
                        }
                    }
                    BirdseyeSource::Cached => {
                        for cam in &birdseye_cams {
                            if !plan.archive_targets.contains_key(cam)
                                && !state.cached_frames.contains_key(cam)
                            {
                                plan.fetches
                                    .entry((cam.clone(), slot_epoch))
                                    .or_default()
                                    .birdseye = true;
                            }
                        }
                    }
                }
                plan.birdseye = Some(BirdseyePlan {
                    name: config.birdseye.name.clone(),
                    slot_epoch,
                    cameras: birdseye_cams,
                    source: config.birdseye.source,
                });
            }
        }
    }

    plan
}

pub fn is_birdseye_state_key(key: &str) -> bool {
    key.starts_with(BIRDSEYE_STATE_PREFIX)
}

pub fn birdseye_state_key(name: &str) -> String {
    format!("{BIRDSEYE_STATE_PREFIX}{name}")
}

fn gcd(mut a: i64, mut b: i64) -> i64 {
    while b != 0 {
        let t = b;
        b = a % b;
        a = t;
    }
    a.abs()
}

fn lcm_checked(a: i64, b: i64) -> Option<i64> {
    if a == 0 || b == 0 {
        return None;
    }
    (a / gcd(a, b)).checked_mul(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn test_config() -> Config {
        let mut cfg = Config::default();
        cfg.frigate.recording_delay = Duration::from_secs(60);
        cfg.cameras.default_interval = Duration::from_secs(15 * 60);
        cfg.cameras
            .intervals
            .insert("driveway".to_string(), Duration::from_secs(5 * 60));
        cfg.birdseye.interval = BirdseyeSchedule::Duration(Duration::from_secs(15 * 60));
        cfg
    }

    #[test]
    fn compute_slot_snaps_down() {
        assert_eq!(compute_slot(1_000, 900), 900);
        assert_eq!(compute_slot(900, 900), 900);
        assert_eq!(compute_slot(899, 900), 0);
        assert_eq!(compute_slot(1_799, 300), 1_500);
    }

    #[test]
    fn deduplicates_archive_and_fresh_birdseye_fetches() {
        let cfg = test_config();
        let cams = vec!["driveway".to_string(), "yard".to_string()];
        let state = State::default();

        // effective_now = 1800 -> both driveway (5m) and yard (15m) and birdseye (15m) hit slot 1800
        let plan = build_tick_plan(1860, &cams, &cfg, &state, false);
        assert_eq!(plan.fetches.len(), 2);
        assert_eq!(
            plan.fetches.get(&("driveway".to_string(), 1800)),
            Some(&FetchPurpose {
                archive: true,
                birdseye: true
            })
        );
        assert_eq!(
            plan.fetches.get(&("yard".to_string(), 1800)),
            Some(&FetchPurpose {
                archive: true,
                birdseye: true
            })
        );
    }

    #[test]
    fn fresh_birdseye_fetches_non_due_slow_camera_without_archiving() {
        let mut cfg = test_config();
        cfg.cameras
            .intervals
            .insert("solar".to_string(), Duration::from_secs(3600));
        cfg.birdseye.source = BirdseyeSource::Fresh;

        let cams = vec!["yard".to_string(), "solar".to_string()];
        let mut state = State::default();
        // solar already captured at slot 0; yard at slot 0
        state.last_slot.insert("solar".to_string(), 0);
        state.last_slot.insert("yard".to_string(), 0);
        state.last_slot.insert(birdseye_state_key("birdseye"), 0);

        // effective_now = 900 -> yard due (900), solar NOT due (still slot 0), birdseye due (900)
        let plan = build_tick_plan(960, &cams, &cfg, &state, false);
        assert_eq!(plan.archive_targets.len(), 1);
        assert!(plan.archive_targets.contains_key("yard"));
        assert_eq!(
            plan.fetches.get(&("solar".to_string(), 900)),
            Some(&FetchPurpose {
                archive: false,
                birdseye: true
            })
        );
        assert_eq!(plan.birdseye.unwrap().slot_epoch, 900);
    }

    #[test]
    fn birdseye_any_and_all_modes() {
        let mut cfg = test_config();
        cfg.cameras
            .intervals
            .insert("slow".to_string(), Duration::from_secs(30 * 60));
        cfg.birdseye.interval = BirdseyeSchedule::Any;
        let cams = vec!["driveway".to_string(), "slow".to_string()];
        let mut state = State::default();
        state.last_slot.insert("driveway".to_string(), 0);
        state.last_slot.insert("slow".to_string(), 0);
        state.last_slot.insert(birdseye_state_key("birdseye"), 0);

        // At effective_now = 300, only driveway is due -> ANY triggers birdseye
        let plan_any = build_tick_plan(360, &cams, &cfg, &state, false);
        assert!(plan_any.birdseye.is_some());

        // Under ALL (LCM(300, 1800) = 1800), effective_now = 300 is still slot 0 -> NOT due
        cfg.birdseye.interval = BirdseyeSchedule::All;
        let plan_all_early = build_tick_plan(360, &cams, &cfg, &state, false);
        assert!(plan_all_early.birdseye.is_none());

        // At effective_now = 1800 -> ALL IS due
        let plan_all_hit = build_tick_plan(1860, &cams, &cfg, &state, false);
        assert_eq!(plan_all_hit.birdseye.unwrap().slot_epoch, 1800);
    }

    #[test]
    fn resolve_camera_list_respects_order_and_exclude() {
        let mut cfg = Config::default();
        cfg.cameras.exclude = vec!["indoor".to_string()];
        cfg.cameras.order = vec!["yard".to_string(), "missing".to_string()];
        let discovered = vec![
            "front".to_string(),
            "garage".to_string(),
            "indoor".to_string(),
            "yard".to_string(),
        ];
        assert_eq!(
            resolve_camera_list(&discovered, &cfg),
            vec!["yard", "front", "garage"]
        );
    }

    #[test]
    fn cached_birdseye_fetches_uncached_camera_once() {
        use crate::state::CachedFrameMeta;

        let mut cfg = test_config();
        cfg.cameras
            .intervals
            .insert("solar".to_string(), Duration::from_secs(3600));
        cfg.birdseye.source = BirdseyeSource::Cached;

        let cams = vec!["yard".to_string(), "solar".to_string()];
        let mut state = State::default();
        state.last_slot.insert("solar".to_string(), 0);
        state.last_slot.insert("yard".to_string(), 0);
        state.last_slot.insert(birdseye_state_key("birdseye"), 0);

        // First run with empty cache: solar is not due for archive, so cached birdseye fetches it once.
        let plan_first = build_tick_plan(960, &cams, &cfg, &state, false);
        assert_eq!(
            plan_first.fetches.get(&("solar".to_string(), 900)),
            Some(&FetchPurpose {
                archive: false,
                birdseye: true
            })
        );

        // Once cached, subsequent non-due birdseye ticks do not refetch solar.
        state.cached_frames.insert(
            "solar".to_string(),
            CachedFrameMeta {
                captured_at: 900,
                is_fallback: false,
            },
        );
        let plan_second = build_tick_plan(960, &cams, &cfg, &state, false);
        assert!(!plan_second.fetches.contains_key(&("solar".to_string(), 900)));
    }

    #[test]
    fn resolve_camera_list_filters_invalid_names() {
        let cfg = Config::default();
        let discovered = vec![
            "front".to_string(),
            "../escape".to_string(),
            "bad?query=1".to_string(),
            "yard".to_string(),
        ];

        assert_eq!(resolve_camera_list(&discovered, &cfg), vec!["front", "yard"]);
    }

    #[test]
    fn skipped_slot_suppresses_retry_until_next_slot_or_force() {
        let cfg = test_config();
        let cams = vec!["yard".to_string()];
        let mut state = State::default();
        state.last_skipped_slot.insert("yard".to_string(), 900);
        state
            .last_skipped_slot
            .insert(birdseye_state_key("birdseye"), 900);

        // effective_now = 960 -> still slot 900 for yard (15m) and birdseye (15m)
        let same_slot = build_tick_plan(1020, &cams, &cfg, &state, false);
        assert!(!same_slot.has_work());

        // force overrides last_skipped_slot
        let forced = build_tick_plan(1020, &cams, &cfg, &state, true);
        assert!(forced.archive_targets.contains_key("yard"));
        assert!(forced.birdseye.is_some());

        // effective_now = 1800 -> next slot triggers again
        let next_slot = build_tick_plan(1860, &cams, &cfg, &state, false);
        assert_eq!(next_slot.archive_targets.get("yard"), Some(&1800));
        assert_eq!(next_slot.birdseye.unwrap().slot_epoch, 1800);
    }
}
