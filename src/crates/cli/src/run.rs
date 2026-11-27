use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

/// Pick the program to run from `<out>/bin`.
pub fn find_binary(out: &Path, wanted: Option<&str>, job_name: &str) -> Result<PathBuf> {
    let bin_dir = out.join("bin");
    let Ok(entries) = std::fs::read_dir(&bin_dir) else {
        let top: Vec<String> = std::fs::read_dir(out)
            .map(|d| {
                d.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        bail!(
            "the build produced no bin/ directory (top level: {}); nothing to run",
            top.join(", ")
        );
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|e| {
            // follow symlinks: many installs link bin/foo -> foo-1.2
            std::fs::metadata(e.path())
                .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
        })
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();

    if let Some(w) = wanted {
        if names.iter().any(|n| n == w) {
            return Ok(bin_dir.join(w));
        }
        bail!("no program {w:?} in bin/ (available: {})", names.join(", "));
    }
    match names.as_slice() {
        [] => bail!("bin/ contains no executables"),
        [one] => Ok(bin_dir.join(one)),
        many => match many.iter().find(|n| n.as_str() == job_name) {
            Some(n) => Ok(bin_dir.join(n)),
            None => bail!(
                "several programs in bin/: {}; choose one with --bin",
                many.join(", ")
            ),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn out_with(files: &[(&str, u32)]) -> tempfile::TempDir {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir(t.path().join("bin")).unwrap();
        for (name, mode) in files {
            let p = t.path().join("bin").join(name);
            std::fs::write(&p, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(*mode)).unwrap();
        }
        t
    }

    #[test]
    fn single_executable_is_chosen() {
        let t = out_with(&[("lz4", 0o755), ("README", 0o644)]);
        assert!(
            find_binary(t.path(), None, "x")
                .unwrap()
                .ends_with("bin/lz4")
        );
    }

    #[test]
    fn several_need_a_hint_or_a_matching_name() {
        let t = out_with(&[("lz4", 0o755), ("lz4c", 0o755)]);
        assert!(
            find_binary(t.path(), None, "other")
                .unwrap_err()
                .to_string()
                .contains("--bin")
        );
        assert!(
            find_binary(t.path(), None, "lz4")
                .unwrap()
                .ends_with("bin/lz4")
        );
        assert!(
            find_binary(t.path(), Some("lz4c"), "other")
                .unwrap()
                .ends_with("bin/lz4c")
        );
        assert!(
            find_binary(t.path(), Some("nope"), "x")
                .unwrap_err()
                .to_string()
                .contains("available: lz4, lz4c")
        );
    }

    #[test]
    fn missing_or_empty_bin_is_explained() {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir(t.path().join("lib")).unwrap();
        assert!(
            find_binary(t.path(), None, "x")
                .unwrap_err()
                .to_string()
                .contains("no bin/ directory (top level: lib)")
        );
        let e = out_with(&[("data", 0o644)]);
        assert!(
            find_binary(e.path(), None, "x")
                .unwrap_err()
                .to_string()
                .contains("no executables")
        );
    }

    #[test]
    fn symlinked_programs_count() {
        let t = out_with(&[("tool-1.2", 0o755)]);
        std::os::unix::fs::symlink("tool-1.2", t.path().join("bin/tool")).unwrap();
        let err = find_binary(t.path(), None, "tool").unwrap();
        assert!(err.ends_with("bin/tool"));
    }
}
