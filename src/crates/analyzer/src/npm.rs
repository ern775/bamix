//! The packages a project's `package-lock.json` installs.

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail};
use common::NodePackage;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Lock {
    lockfile_version: u32,
    #[serde(default)]
    packages: BTreeMap<String, Entry>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    resolved: Option<String>,
    integrity: Option<String>,
    #[serde(default)]
    dev: bool,
    #[serde(default)]
    optional: bool,
    #[serde(default)]
    link: bool,
    /// Comes inside the tarball of the package that bundles it.
    #[serde(default)]
    in_bundle: bool,
    #[serde(default)]
    has_install_script: bool,
    os: Option<Vec<String>>,
    cpu: Option<Vec<String>>,
}

#[derive(Debug)]
pub(crate) struct Locked {
    pub packages: Vec<NodePackage>,
    pub dev_packages: Vec<NodePackage>,
    /// Optional packages limited to some platforms.
    pub skipped: Vec<String>,
    pub install_scripts: Vec<String>,
}

/// `dependencies` are the names `package.json` requires, to notice a lock that is out of date.
/// The lock's dev packages are collected only if `dev_dependencies` is not empty.
pub(crate) fn packages(
    lock: &str,
    dependencies: &[String],
    dev_dependencies: &[String],
) -> Result<Locked> {
    let lock: Lock = serde_json::from_str(lock).context("package-lock.json is invalid")?;
    if !matches!(lock.lockfile_version, 2 | 3) {
        bail!(
            "package-lock.json has lockfileVersion {}; recreate it with npm 7 or newer",
            lock.lockfile_version
        );
    }
    for name in dependencies.iter().chain(dev_dependencies) {
        if !lock.packages.contains_key(&format!("node_modules/{name}")) {
            bail!("package-lock.json is out of date: {name} is not in it");
        }
    }

    let mut locked = Locked {
        packages: Vec::new(),
        dev_packages: Vec::new(),
        skipped: Vec::new(),
        install_scripts: Vec::new(),
    };
    for (path, entry) in lock.packages {
        if !path.starts_with("node_modules/")
            || (entry.dev && dev_dependencies.is_empty())
            || entry.in_bundle
        {
            continue;
        }
        if entry.link {
            bail!("{path} is a link to a local directory, which is not supported yet");
        }
        if entry.optional && (entry.os.is_some() || entry.cpu.is_some()) {
            locked.skipped.push(path);
            continue;
        }
        let url = entry
            .resolved
            .filter(|u| u.starts_with("https://"))
            .with_context(|| format!("{path} has no https url in package-lock.json"))?;
        let integrity = entry
            .integrity
            .as_deref()
            .and_then(|i| i.split_whitespace().find(|h| h.starts_with("sha512-")))
            .with_context(|| format!("{path} has no sha512 in package-lock.json"))?
            .to_string();
        if entry.has_install_script {
            locked.install_scripts.push(path.clone());
        }
        let list = if entry.dev {
            &mut locked.dev_packages
        } else {
            &mut locked.packages
        };
        list.push(NodePackage {
            path,
            url,
            integrity,
            arch: None,
        });
    }
    Ok(locked)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCK: &str = r#"{
        "lockfileVersion": 3,
        "packages": {
            "": { "dependencies": { "a": "1" } },
            "node_modules/a": {
                "resolved": "https://example.com/a.tgz",
                "integrity": "sha1-old sha512-a",
                "hasInstallScript": true
            },
            "node_modules/a/node_modules/b": { "inBundle": true },
            "node_modules/mac": { "optional": true, "os": ["darwin"] },
            "node_modules/tool": {
                "dev": true,
                "resolved": "https://example.com/tool.tgz",
                "integrity": "sha512-t"
            }
        }
    }"#;

    #[test]
    fn collects_the_packages_needed_at_run_time() {
        let locked = packages(LOCK, &["a".into()], &[]).unwrap();
        assert_eq!(locked.packages.len(), 1);
        assert_eq!(locked.packages[0].path, "node_modules/a");
        assert_eq!(locked.packages[0].integrity, "sha512-a");
        assert_eq!(locked.skipped, ["node_modules/mac"]);
        assert_eq!(locked.install_scripts, ["node_modules/a"]);
        assert!(locked.dev_packages.is_empty());
    }

    #[test]
    fn dev_packages_are_kept_apart() {
        let locked = packages(LOCK, &["a".into()], &["tool".into()]).unwrap();
        assert_eq!(locked.packages.len(), 1);
        assert_eq!(locked.dev_packages.len(), 1);
        assert_eq!(locked.dev_packages[0].path, "node_modules/tool");
        let err = packages(LOCK, &[], &["new".into()]).unwrap_err();
        assert!(err.to_string().contains("out of date"), "{err}");
    }

    #[test]
    fn refuses_what_it_cannot_fetch() {
        for (from, to, why) in [
            ("\"lockfileVersion\": 3", "\"lockfileVersion\": 1", "npm 7"),
            ("https://example.com/a.tgz", "git+ssh://x/a", "https url"),
            ("sha512-a", "sha256-a", "sha512"),
            (
                "\"hasInstallScript\": true",
                "\"link\": true",
                "local directory",
            ),
        ] {
            let err = packages(&LOCK.replace(from, to), &[], &[]).unwrap_err();
            assert!(err.to_string().contains(why), "{err}");
        }
        let err = packages(LOCK, &["new".into()], &[]).unwrap_err();
        assert!(err.to_string().contains("out of date"), "{err}");
    }
}
