//! Read-only view of an untrusted repository checkout.
//!
//! Symlinks are never followed: a hostile repo could otherwise point `Makefile` at a local
//! file and have its contents show up in analysis output.

use std::path::PathBuf;

const MAX_READ_BYTES: u64 = 512 * 1024;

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

    /// The first name from `names` that exists, in the order given.
    pub fn first_existing<'a>(&self, names: &[&'a str]) -> Option<&'a str> {
        names.iter().copied().find(|n| self.has(n))
    }
}
