//! Copies a result from a worker into the local store.

use std::path::Path;

use anyhow::{Context, Result, bail};
use pairing::Record;
use tokio::process::Command;

use crate::forward::Forwarder;

/// Copies `path` and its closure from the worker and links it at `link`, which keeps it from
/// being garbage collected.
pub async fn fetch(record: &Record, path: &str, nix_bin: &Path, link: &Path) -> Result<()> {
    check_store_path(path)?;
    let cache = Forwarder::start(record).await?;

    let mut copy = nix(nix_bin);
    copy.args(["copy", "--from", &cache.url])
        .args(["--option", "extra-trusted-public-keys", &record.public_key])
        // The port is new every time, so nothing nix remembers about it is of use.
        .args(["--option", "narinfo-cache-negative-ttl", "0"])
        .args(["--option", "narinfo-cache-positive-ttl", "0"])
        .arg(path)
        .env("no_proxy", "127.0.0.1");
    let status = copy.status().await.context("failed to run nix")?;
    if !status.success() {
        bail!("copying {path} from {} failed", record.name);
    }

    let status = nix(nix_bin)
        .args(["build", path, "--out-link"])
        .arg(link)
        .status()
        .await
        .context("failed to run nix")?;
    if !status.success() {
        bail!("cannot link {path} at {}", link.display());
    }
    Ok(())
}

fn nix(bin: &Path) -> Command {
    let mut c = Command::new(bin);
    c.args(["--extra-experimental-features", "nix-command"])
        .kill_on_drop(true);
    c
}

/// The path comes from the worker and becomes a nix argument.
fn check_store_path(path: &str) -> Result<()> {
    let ok = path.strip_prefix("/nix/store/").is_some_and(|name| {
        name.len() > 33
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+-._?=".contains(&b))
    });
    if !ok {
        bail!("the worker returned an invalid store path: {path:?}");
    }
    Ok(())
}
