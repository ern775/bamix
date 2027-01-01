//! What two machines need to trust each other: the worker's identity, the record it hands to a
//! client, and the client's list of those records.

mod files;
mod identity;
mod machines;
mod record;

pub use identity::{CODE_PIN_LEN, WorkerState};
pub use machines::Machines;
pub use record::{DEFAULT_PORT, Record, check_name, with_default_port};

use std::path::PathBuf;

use anyhow::{Context, Result};

fn xdg(var: &str, fallback: &str) -> Result<PathBuf> {
    let base = match std::env::var_os(var).map(PathBuf::from) {
        Some(p) if p.is_absolute() => p,
        _ => PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).join(fallback),
    };
    Ok(base.join("bamix"))
}

pub fn default_worker_dir() -> Result<PathBuf> {
    Ok(xdg("XDG_STATE_HOME", ".local/state")?.join("worker"))
}

pub fn default_source_cache() -> Result<PathBuf> {
    Ok(xdg("XDG_CACHE_HOME", ".cache")?.join("git"))
}

pub fn default_machines_file() -> Result<PathBuf> {
    Ok(xdg("XDG_CONFIG_HOME", ".config")?.join("machines.json"))
}
