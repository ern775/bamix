//! Read-only view of an untrusted repository checkout.
//!
//! Symlinks are never followed: a hostile repo could otherwise point `Makefile` at a local
//! file and have its contents show up in analysis output.

use std::path::PathBuf;

use anyhow::{Context, Result, bail};

const MAX_READ_BYTES: u64 = 512 * 1024;
/// `uv.lock` lists every wheel of every package.
const MAX_LOCK_BYTES: u64 = 8 * 1024 * 1024;

pub struct RepoFiles {
    root: PathBuf,
}

impl RepoFiles {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// True if `rel` exists and is not a symlink (files and directories both count).
    pub fn has(&self, rel: &str) -> bool {
        std::fs::symlink_metadata(self.root.join(rel))
            .map(|m| !m.file_type().is_symlink())
            .unwrap_or(false)
    }

    /// Contents of a regular file up to 512 KiB (lossy UTF-8).
    pub fn read(&self, rel: &str) -> Option<String> {
        let path = self.root.join(rel);
        let meta = std::fs::symlink_metadata(&path).ok()?;
        if !meta.file_type().is_file() || meta.len() > MAX_READ_BYTES {
            return None;
        }
        let bytes = std::fs::read(path).ok()?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// Reads a file the repository uses to override detection. Unlike `read`, a file that
    /// exists but cannot be used (symlink, too large, not a regular file) is an error, so the
    /// override is never skipped silently.
    pub fn read_override(&self, rel: &str) -> Result<Option<String>> {
        self.read_strict(rel, MAX_READ_BYTES)
    }

    /// Like `read_override`, with room for a large lock file.
    pub fn read_lock(&self, rel: &str) -> Result<Option<String>> {
        self.read_strict(rel, MAX_LOCK_BYTES)
    }

    fn read_strict(&self, rel: &str, max: u64) -> Result<Option<String>> {
        let path = self.root.join(rel);
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("cannot read {rel}")),
        };
        if meta.file_type().is_symlink() {
            bail!("{rel} is a symlink; symlinks in the repository are not followed");
        }
        if !meta.file_type().is_file() {
            bail!("{rel} is not a regular file");
        }
        if meta.len() > max {
            bail!("{rel} is larger than {} KiB", max / 1024);
        }
        let bytes = std::fs::read(&path).with_context(|| format!("cannot read {rel}"))?;
        String::from_utf8(bytes)
            .map(Some)
            .map_err(|_| anyhow::anyhow!("{rel} is not valid UTF-8"))
    }

    /// The first name from `names` that exists, in the order given.
    pub fn first_existing<'a>(&self, names: &[&'a str]) -> Option<&'a str> {
        names.iter().copied().find(|n| self.has(n))
    }
}
