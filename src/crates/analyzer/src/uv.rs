//! The wheels a project's `uv.lock` pins. pip picks from them by the markers and tags of the
//! builder, so this only has to collect every one that could be needed.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail};
use common::Wheel;
use serde::Deserialize;

#[derive(Deserialize)]
struct Lock {
    #[serde(default)]
    package: Vec<Package>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Package {
    name: String,
    version: Option<String>,
    source: BTreeMap<String, toml::Value>,
    #[serde(default)]
    dependencies: Vec<Dependency>,
    #[serde(default)]
    optional_dependencies: BTreeMap<String, Vec<Dependency>>,
    #[serde(default)]
    wheels: Vec<LockedWheel>,
}

impl Package {
    fn is_project(&self) -> bool {
        ["editable", "virtual"]
            .iter()
            .any(|k| self.source.get(*k).and_then(|v| v.as_str()) == Some("."))
    }
}

#[derive(Deserialize)]
struct Dependency {
    name: String,
    /// Only written when the lock has several versions of the package.
    version: Option<String>,
    #[serde(default)]
    extra: Vec<String>,
}

#[derive(Deserialize)]
struct LockedWheel {
    url: Option<String>,
    hash: Option<String>,
}

#[derive(Debug)]
pub(crate) struct Locked {
    pub wheels: Vec<Wheel>,
    /// Dependencies without a wheel for Linux. Some may only be for other platforms.
    pub skipped: Vec<String>,
}

/// Everything reachable from the project's runtime dependencies; dev groups and the
/// project's own extras are left out.
pub(crate) fn wheels(lock: &str) -> Result<Locked> {
    let lock: Lock = toml::from_str(lock).context("uv.lock is invalid")?;
    let packages = lock.package;
    let root = packages
        .iter()
        .position(Package::is_project)
        .context("uv.lock has no entry for this project")?;

    let mut todo = vec![(root, None::<&str>)];
    let mut seen = BTreeSet::new();
    let mut needed = BTreeSet::new();
    while let Some((i, extra)) = todo.pop() {
        if !seen.insert((i, extra)) {
            continue;
        }
        needed.insert(i);
        let dependencies = match extra {
            None => Some(&packages[i].dependencies),
            Some(extra) => packages[i].optional_dependencies.get(extra),
        };
        for d in dependencies.into_iter().flatten() {
            let matching = packages.iter().enumerate().filter(|(_, p)| {
                p.name == d.name && (d.version.is_none() || d.version == p.version)
            });
            for (j, _) in matching {
                todo.push((j, None));
                todo.extend(d.extra.iter().map(|e| (j, Some(e.as_str()))));
            }
        }
    }
    needed.remove(&root);

    let mut wheels = BTreeMap::new();
    let mut skipped = BTreeSet::new();
    for p in needed.into_iter().map(|i| &packages[i]) {
        if !p.source.contains_key("registry") {
            bail!(
                "dependency {} does not come from a package index, which is not supported yet",
                p.name
            );
        }
        let mut found = false;
        for w in &p.wheels {
            let Some(url) = &w.url else {
                continue;
            };
            let mut wheel = Wheel {
                url: url.clone(),
                sha256: String::new(),
            };
            if wheel.target().is_none() {
                continue;
            }
            wheel.sha256 = w
                .hash
                .as_deref()
                .and_then(|h| h.strip_prefix("sha256:"))
                .with_context(|| format!("uv.lock has no sha256 for {}", p.name))?
                .to_string();
            wheels.insert(url.clone(), wheel);
            found = true;
        }
        if !found {
            skipped.insert(p.name.clone());
        }
    }
    Ok(Locked {
        wheels: wheels.into_values().collect(),
        skipped: skipped.into_iter().collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCK: &str = r#"
        version = 1

        [[package]]
        name = "app"
        version = "0.1.0"
        source = { editable = "." }
        dependencies = [{ name = "a", extra = ["x"] }, { name = "native" }]

        [package.dev-dependencies]
        dev = [{ name = "unused" }]

        [[package]]
        name = "a"
        version = "1.0"
        source = { registry = "https://pypi.org/simple" }
        wheels = [{ url = "https://example.com/a-1.0-py3-none-any.whl", hash = "sha256:aa" }]

        [package.optional-dependencies]
        x = [{ name = "b", version = "2.0" }]

        [[package]]
        name = "b"
        version = "1.0"
        source = { registry = "https://pypi.org/simple" }
        wheels = [{ url = "https://example.com/b-1.0-py3-none-any.whl", hash = "sha256:b1" }]

        [[package]]
        name = "b"
        version = "2.0"
        source = { registry = "https://pypi.org/simple" }
        wheels = [{ url = "https://example.com/b-2.0-py3-none-any.whl", hash = "sha256:b2" }]

        [[package]]
        name = "native"
        version = "1.0"
        source = { registry = "https://pypi.org/simple" }
        wheels = [{ url = "https://example.com/native-1.0-cp312-cp312-win_amd64.whl", hash = "sha256:cc" }]

        [[package]]
        name = "unused"
        version = "1.0"
        source = { registry = "https://pypi.org/simple" }
        wheels = [{ url = "https://example.com/unused-1.0-py3-none-any.whl", hash = "sha256:dd" }]
    "#;

    #[test]
    fn collects_the_wheels_of_runtime_dependencies() {
        let locked = wheels(LOCK).unwrap();
        let hashes: Vec<&str> = locked.wheels.iter().map(|w| w.sha256.as_str()).collect();
        assert_eq!(hashes, ["aa", "b2"]);
        assert_eq!(locked.skipped, ["native"]);
    }

    #[test]
    fn collects_compiled_wheels_for_linux() {
        let lock = LOCK.replace("win_amd64", "manylinux_2_17_x86_64");
        let locked = wheels(&lock).unwrap();
        let hashes: Vec<&str> = locked.wheels.iter().map(|w| w.sha256.as_str()).collect();
        assert_eq!(hashes, ["aa", "b2", "cc"]);
        assert!(locked.skipped.is_empty());
    }

    #[test]
    fn refuses_dependencies_from_elsewhere() {
        let lock = LOCK.replacen(
            r#"registry = "https://pypi.org/simple""#,
            r#"git = "https://example.com/a""#,
            1,
        );
        let err = wheels(&lock).unwrap_err().to_string();
        assert!(err.contains("package index"), "{err}");
    }
}
