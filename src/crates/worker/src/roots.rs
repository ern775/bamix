//! GC roots for build results, held for as long as a `GcRoots` value lives.

use std::fs::{DirBuilder, File};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

pub struct GcRoots {
    dir: PathBuf,
    _lock: File,
}

impl GcRoots {
    /// Takes exclusive ownership of `dir` and drops roots left behind by a killed process.
    pub fn open(dir: &Path) -> Result<Self> {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("cannot create root dir {}", dir.display()))?;
        let dir = dir.canonicalize()?;
        let lock = File::create(dir.join("lock"))?;
        lock.try_lock()
            .with_context(|| format!("{} is used by another process", dir.display()))?;
        remove_links(&dir)?;
        Ok(Self { dir, _lock: lock })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

impl Drop for GcRoots {
    fn drop(&mut self) {
        let _ = remove_links(&self.dir);
    }
}

fn remove_links(dir: &Path) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_symlink() {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    fn is_present(p: &Path) -> bool {
        p.symlink_metadata().is_ok()
    }

    #[test]
    fn links_are_removed_on_open_and_drop_but_files_stay() {
        let t = tempfile::tempdir().unwrap();
        let (stale, live, file) = (
            t.path().join("stale"),
            t.path().join("live"),
            t.path().join("notes"),
        );
        symlink("/nix/store/x", &stale).unwrap();
        std::fs::write(&file, "keep").unwrap();

        let roots = GcRoots::open(t.path()).unwrap();
        assert!(!is_present(&stale) && is_present(&file));

        symlink("/nix/store/y", &live).unwrap();
        drop(roots);
        assert!(!is_present(&live) && is_present(&file));
    }

    #[test]
    fn second_owner_is_refused_and_removes_nothing() {
        let t = tempfile::tempdir().unwrap();
        let _first = GcRoots::open(t.path()).unwrap();
        let live = t.path().join("live");
        symlink("/nix/store/y", &live).unwrap();
        assert!(GcRoots::open(t.path()).is_err());
        assert!(is_present(&live));
    }
}
