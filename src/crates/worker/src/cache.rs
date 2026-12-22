//! Pushes a build result to the binary cache.
//!
//! Paths without a signature are signed with the worker key, then the closure is copied
//! with `nix copy` over ssh-ng. Paths that already carry a signature (anything fetched
//! from cache.nixos.org) are left alone: the worker key only vouches for what the worker
//! built. The cache machine accepts the paths because it trusts the worker's public key
//! (see `nixos/bamix-cache.nix`), so the push user does not need to be a trusted user.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use common::ClosureEntry;

use crate::runner::{RunOptions, nix_output, nix_output_timeout};

#[derive(Debug, Clone)]
pub struct CacheConfig {
    /// Destination store URI, e.g. `ssh-ng://bamix-push@laptop`.
    pub store_uri: String,
    /// Secret key file made with `nix-store --generate-binary-cache-key`.
    pub signing_key: PathBuf,
}

/// Paths signed per `nix store sign` call, to stay well below argument length limits.
const SIGN_BATCH: usize = 100;

pub async fn sign<'a>(
    opts: &RunOptions,
    key: &Path,
    entries: impl Iterator<Item = &'a ClosureEntry>,
) -> Result<()> {
    let key = key.to_string_lossy();
    let paths: Vec<&str> = entries.map(|e| e.path.as_str()).collect();
    for batch in paths.chunks(SIGN_BATCH) {
        let mut args = vec!["store", "sign", "--key-file", &key];
        args.extend_from_slice(batch);
        nix_output(opts, &args)
            .await
            .context("signing paths failed")?;
    }
    Ok(())
}

/// Signs the unsigned paths of `closure`, then copies `out_path` and its closure to the cache.
pub async fn push(
    opts: &RunOptions,
    cfg: &CacheConfig,
    out_path: &str,
    closure: &[ClosureEntry],
) -> Result<()> {
    if !cfg.store_uri.starts_with("ssh-ng://") && !cfg.store_uri.starts_with("ssh://") {
        bail!(
            "cache store URI must be ssh-ng:// or ssh://: {:?}",
            cfg.store_uri
        );
    }
    if !cfg.signing_key.is_file() {
        bail!("signing key not found: {}", cfg.signing_key.display());
    }
    let unsigned = closure.iter().filter(|e| e.signatures.is_empty());
    sign(opts, &cfg.signing_key, unsigned).await?;
    nix_output_timeout(
        opts,
        &["copy", "--to", &cfg.store_uri, out_path],
        opts.push_timeout,
    )
    .await
    .with_context(|| format!("copying {out_path} to {} failed", cfg.store_uri))?;
    Ok(())
}
