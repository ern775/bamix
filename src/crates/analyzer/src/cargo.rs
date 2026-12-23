//! Git dependencies of a Cargo project. `Cargo.lock` records a checksum for registry crates
//! but only a commit for these, so each commit is fetched and hashed when the job is created.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::source::{self, FetchOptions};

#[derive(Deserialize)]
struct Lock {
    #[serde(default)]
    package: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    version: String,
    source: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct GitDependency {
    /// `<name>-<version>`, how `importCargoLock` refers to it.
    key: String,
    url: String,
    rev: String,
}

/// One entry per commit: crates of the same repository share its hash.
fn git_dependencies(lock: &str) -> Result<Vec<GitDependency>> {
    let lock: Lock = toml::from_str(lock).context("Cargo.lock is invalid")?;
    let mut seen = BTreeSet::new();
    let mut found = Vec::new();
    for p in lock.package {
        let Some(git) = p.source.as_deref().and_then(|s| s.strip_prefix("git+")) else {
            continue;
        };
        let (url, rev) = git
            .split_once('#')
            .with_context(|| format!("Cargo.lock names no commit for {}", p.name))?;
        // `?branch=`, `?tag=` or `?rev=` only say how the commit was chosen
        let url = url.split_once('?').map_or(url, |(url, _)| url);
        if seen.insert(rev.to_string()) {
            found.push(GitDependency {
                key: format!("{}-{}", p.name, p.version),
                url: url.into(),
                rev: rev.into(),
            });
        }
    }
    Ok(found)
}

pub(crate) fn git_hashes(opts: &FetchOptions, lock: &str) -> Result<BTreeMap<String, String>> {
    git_dependencies(lock)?
        .into_iter()
        .map(|d| {
            let hash = hash(opts, &d).with_context(|| format!("git dependency {}", d.key))?;
            Ok((d.key, hash))
        })
        .collect()
}

fn hash(opts: &FetchOptions, d: &GitDependency) -> Result<String> {
    let tmp = tempfile::tempdir().context("cannot create temp dir")?;
    source::fetch_checkout(opts, &d.url, &d.rev, tmp.path())?;
    if source::has_submodules(tmp.path()) {
        bail!("{} uses git submodules, which are not supported yet", d.url);
    }
    source::hash_checkout(opts, tmp.path())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_git_dependency_per_commit() {
        let lock = r#"
            [[package]]
            name = "root"
            version = "0.1.0"

            [[package]]
            name = "serde"
            version = "1.0.0"
            source = "registry+https://github.com/rust-lang/crates.io-index"

            [[package]]
            name = "a"
            version = "1.0.0"
            source = "git+https://example.com/ws?branch=main#abc"

            [[package]]
            name = "b"
            version = "2.0.0"
            source = "git+https://example.com/ws?branch=main#abc"
        "#;
        assert_eq!(
            git_dependencies(lock).unwrap(),
            [GitDependency {
                key: "a-1.0.0".into(),
                url: "https://example.com/ws".into(),
                rev: "abc".into(),
            }]
        );
    }
}
