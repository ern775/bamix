//! Vendored Go modules. `go.sum` has no hash Nix can use for them, so the modules are fetched
//! once when the job is created and Nix reports the hash of what it got.

use std::process::Command;

use anyhow::{Context, Result, bail};
use common::JobSpec;

use crate::source::{self, FetchOptions};

/// Valid but never matching, so Nix fails and names the real hash.
pub(crate) const UNKNOWN_HASH: &str = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

pub(crate) fn vendor_hash(opts: &FetchOptions, spec: &JobSpec) -> Result<String> {
    let tmp = tempfile::tempdir().context("cannot create temp dir")?;
    common::render(spec)?.write_to(tmp.path())?;
    let built = source::run(
        Command::new(&opts.nix_bin)
            .args(["--extra-experimental-features", "nix-command"])
            .args(["build", "--no-link", "-f"])
            .arg(tmp.path().join("default.nix"))
            .arg("goModules"),
        "fetching the Go modules",
        opts.timeout,
    );
    match built {
        Ok(_) => bail!("nix accepted the placeholder hash of the Go modules"),
        Err(e) => reported_hash(&e.to_string()).ok_or(e),
    }
}

/// The `got:` hash of the mismatch against `UNKNOWN_HASH`; other mismatches, such as of the
/// source, are real errors.
fn reported_hash(log: &str) -> Option<String> {
    let mut words = log.split_whitespace();
    words.find(|w| *w == UNKNOWN_HASH)?;
    words.find(|w| *w == "got:")?;
    words.next().map(String::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    const REAL: &str = "sha256-S9W/Quh7StBSLx7ofSaGPcOCOSoqHdm/bGnfEHAE/bk=";

    #[test]
    fn takes_the_hash_only_from_the_placeholder_mismatch() {
        let log = format!(
            "error: hash mismatch in fixed-output derivation '/nix/store/x.drv':\n\
             \x20        specified: {UNKNOWN_HASH}\n\
             \x20           got:    {REAL}\n"
        );
        assert_eq!(reported_hash(&log).as_deref(), Some(REAL));
        assert_eq!(reported_hash(&log.replace(UNKNOWN_HASH, REAL)), None);
        assert_eq!(reported_hash("error: cannot download module"), None);
    }
}
