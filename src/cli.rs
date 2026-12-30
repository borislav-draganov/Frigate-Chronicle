use std::path::PathBuf;

use clap::Parser;

#[derive(Debug, Clone, Parser)]
#[command(
    name = "frigate-chronicle",
    version,
    about = "Periodic Frigate camera snapshot archiver with birdseye grid stitching and rclone sync"
)]
pub struct Cli {
    /// Path to TOML configuration file
    #[arg(
        short,
        long,
        env = "FRIGATE_CHRONICLE_CONFIG",
        default_value = "config.toml"
    )]
    pub config: PathBuf,

    /// Run a single tick and exit instead of looping as a daemon
    #[arg(long)]
    pub once: bool,

    /// Ignore saved last_slot state and capture/stitch immediately
    #[arg(long)]
    pub force: bool,

    /// Plan and log actions without fetching images, writing files, mutating state, or uploading
    #[arg(long)]
    pub dry_run: bool,

    /// Skip rclone move and leave captured JPEGs in the local queue directory
    #[arg(long)]
    pub no_upload: bool,

    /// Show camera intervals, last captured timestamps, and pending queue count, then exit
    #[arg(long)]
    pub status: bool,

    /// Enable debug logging
    #[arg(short, long)]
    pub verbose: bool,
}
