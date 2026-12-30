# frigate-chronicle

Lightweight Rust daemon that periodically archives [Frigate](https://frigate.video/) camera snapshots, stitches a timestamped **birdseye** auto-grid image, and syncs everything off-site with `rclone`.

Built as a tiny, single-binary Docker companion to Frigate — zero ImageMagick, zero OpenSSL, zero cron drift across servers.

## Features

- **Recording-first snapshots & offline protection**: Fetches exact historical frames via `/api/<camera>/recordings/<epoch>/snapshot.jpg` (shifted back by `recording_delay`), falling back to `/api/<camera>/latest.jpg` only when the camera is actually receiving frames (`camera_fps > 0` via `/api/stats`) so offline cameras never archive Frigate's *"No frames have been received"* placeholder.
- **Per-camera schedules**: Set a global `default_interval` (e.g. `15m`) and override individual cameras in `[cameras.intervals]` (e.g. `driveway = "5m"`, `solar = "1h"`).
- **Birdseye auto-grid**: Pure-Rust stitching with aspect-preserving letterboxing (mix 4:3 and 16:9 cameras cleanly), fixed slot ordering, dark `OFFLINE` placeholders on camera failure, and optional positionable embedded TrueType labels with camera name + actual timestamp (`[LIVE]` / `[CACHED]` tags when applicable).
- **Independent birdseye timer**: Schedule birdseye on its own duration (e.g. `15m`), or use `"any"` (whenever any camera captures) or `"all"` (only when all camera intervals align). Choose `source = "fresh"` (temp-fetch non-due cameras for exact sync without cluttering their folders) or `source = "cached"` (reuse last archived frame).
- **Clean folder layouts**: `date_first` (default) or `camera_first`, with month grouping so directories stay manageable.
- **Resilient `rclone move` queue**: Completed JPEGs are atomically staged in `state/tmp/` before entering `queue/`. If your NAS is unreachable, captures remain safely queued and retry on future ticks. Optional `upload_interval` batches uploads.
- **Hot-reload TOML config**: Changes to `config.toml` take effect on the next minute tick without restarting the container (invalid edits log a warning and keep the previous valid config).
- **Docker-first + multi-arch GHCR**: Automated CI builds `linux/amd64` and `linux/arm64` images published to GitHub Container Registry.

## Output Layout

Default (`layout = "date_first"`):

```text
<dest>/
└── 2026-12/
    └── 2026-12-29/
        ├── birdseye/
        │   └── birdseye_2026-12-29_14-15-00.jpg
        ├── driveway/
        │   ├── driveway_2026-12-29_14-05-00.jpg
        │   └── driveway_2026-12-29_14-10-00.jpg
        └── yard/
            └── yard_2026-12-29_14-15-00.jpg
```

Alternative (`layout = "camera_first"`):

```text
<dest>/
├── birdseye/2026-12/2026-12-29/birdseye_2026-12-29_14-15-00.jpg
├── driveway/2026-12/2026-12-29/driveway_2026-12-29_14-05-00.jpg
└── yard/2026-12/2026-12-29/yard_2026-12-29_14-15-00.jpg
```

> **Note:** Filenames use local wall-clock time (`TZ`). In timezones with DST, captures during the repeated autumn fall-back hour can collide with the previous hour's filenames; set `TZ=UTC` if strict collision-free naming is required.

## Quick Start (Docker Compose)

1. Create a site directory on your server (no git checkout needed):

   ```bash
   mkdir -p /srv/frigate-chronicle
   cd /srv/frigate-chronicle
   ```

2. Download `compose.yaml`, `config.example.toml`, and `rclone.conf.example` from this repo. Copy `config.example.toml` → `config.toml` and `rclone.conf.example` → `rclone.conf`, then edit `compose.yaml`, `config.toml`, and `rclone.conf` for your setup (for example, set `TZ` or pin a release tag such as `ghcr.io/borislav-draganov/frigate-chronicle:v0`).

3. Keep `rclone.conf` private and readable by the non-root container user (UID `1000`, GID `1000`; automatic if created as your normal user):

   ```bash
   chmod 600 rclone.conf
   ```

4. Start it:

   ```bash
   docker compose up -d
   docker compose logs -f
   ```

### Tailscale / MagicDNS

If your NAS or remote target is reachable over Tailscale using MagicDNS hostnames, uncomment the host-networking and DNS block in `compose.yaml` and replace `<your-tailnet>.ts.net` with your tailnet domain:

```yaml
    network_mode: host
    dns:
      - 100.100.100.100
    dns_search:
      - <your-tailnet>.ts.net
```

Pair `dns: [100.100.100.100]` with `network_mode: host` so the container can reach Tailscale's local resolver directly. Note that while set as the sole DNS server, all container DNS queries flow through MagicDNS (which forwards non-tailnet domains upstream while `tailscaled` is running).

### Keeping Multiple Servers Synced

Push code changes or tag a release (e.g. `git tag v0.2.0 && git push --tags`). GitHub Actions runs tests, clippy, and publishes native multi-arch images (`linux/amd64` and `linux/arm64`) to `ghcr.io/borislav-draganov/frigate-chronicle`.

On each server:

```bash
docker compose pull && docker compose up -d
```

For hands-off updates, pin a semver tag (e.g. `:v0` or `:v1`) in `compose.yaml` rather than `:latest` and opt in by uncommenting the Watchtower label.

## CLI Reference

```text
frigate-chronicle [OPTIONS]

Options:
  -c, --config <PATH>  Path to TOML config [env: FRIGATE_CHRONICLE_CONFIG] [default: config.toml]
      --once           Run a single tick and exit instead of looping as a daemon
      --force          Ignore saved last_slot state and capture/stitch immediately
      --dry-run        Plan and log actions without fetching images, writing files, or uploading
      --no-upload      Skip rclone move and leave captured JPEGs in the local queue
      --status         Print camera intervals, last captured timestamps, and pending queue count
  -v, --verbose        Enable debug logging
```

Example dry-run inside Docker:

```bash
docker compose run --rm frigate-chronicle --once --dry-run
```

## Configuration & Environment Overrides

See [config.example.toml](config.example.toml) for every option with inline comments. Unknown keys are rejected to catch typos immediately.

The following environment variables override `config.toml`:

- `FRIGATE_CHRONICLE_CONFIG` — config file path
- `FRIGATE_URL` — Frigate base URL
- `RCLONE_CONFIG` — path to `rclone.conf`
- `RCLONE_REMOTE` — rclone remote name
- `RCLONE_DEST` — destination path on the remote
- `STORAGE_QUEUE_DIR` — local queue directory
- `STORAGE_STATE_DIR` — local state directory
- `RUST_LOG` — tracing filter (e.g. `debug`, `info`)

## Bare-Metal / Development

Requires Rust (stable) and `rclone` on `PATH` (for uploads):

```bash
cargo test
cargo clippy --all-targets -- -D warnings
cargo build --release
./target/release/frigate-chronicle --config config.toml --once --dry-run
```

## License

AGPL-3.0-or-later — see [LICENSE](LICENSE). The embedded `LiberationMono-Bold.ttf` font is licensed under the SIL Open Font License 1.1 (`assets/OFL.txt`).

---

*Built for personal Frigate servers — feel free to use it, PRs welcome, support is best-effort.*
