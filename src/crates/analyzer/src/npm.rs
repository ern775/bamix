//! The packages a project's `package-lock.json` installs.

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail};
use common::{Arch, NodePackage};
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
    libc: Option<Vec<String>>,
}

impl Entry {
    /// `Some(None)` if both architectures of a Linux builder need the package, `None` if
    /// neither does.
    fn builders(&self) -> Option<Option<Arch>> {
        if !allows(&self.os, "linux") || !allows(&self.libc, "glibc") {
            return None;
        }
        match (allows(&self.cpu, "x64"), allows(&self.cpu, "arm64")) {
            (true, true) => Some(None),
            (true, false) => Some(Some(Arch::X86_64)),
            (false, true) => Some(Some(Arch::Aarch64)),
            (false, false) => None,
        }
    }
}

/// npm's rule for `os`, `cpu` and `libc`: no `!value`, and `value` if any are named.
fn allows(list: &Option<Vec<String>>, value: &str) -> bool {
    let Some(list) = list else { return true };
    let mut named = list.iter().filter(|v| !v.starts_with('!')).peekable();
    !list.iter().any(|v| v.strip_prefix('!') == Some(value))
        && (named.peek().is_none() || named.any(|v| v == value))
}

#[derive(Debug)]
pub(crate) struct Locked {
    pub packages: Vec<NodePackage>,
    pub dev_packages: Vec<NodePackage>,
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
        // like npm, leave out optional packages that are for other platforms
        let arch = match entry.builders() {
            _ if !entry.optional => None,
            Some(arch) => arch,
            None => continue,
        };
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
            arch,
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
    fn platform_packages_are_kept_for_linux_builders() {
        let entry = |name: &str, limits: &str| {
            format!(
                r#""node_modules/{name}": {{ "optional": true, {limits},
                    "resolved": "https://example.com/{name}.tgz", "integrity": "sha512-a" }}"#
            )
        };
        let entries = [
            entry("x64", r#""os": ["linux"], "cpu": ["x64"]"#),
            entry(
                "arm64",
                r#""os": ["linux"], "cpu": ["arm64"], "libc": ["glibc"]"#,
            ),
            entry("both", r#""os": ["!win32"]"#),
            entry("arm", r#""os": ["linux"], "cpu": ["arm"]"#),
            entry(
                "musl",
                r#""os": ["linux"], "cpu": ["x64"], "libc": ["musl"]"#,
            ),
            entry("win", r#""os": ["win32"], "cpu": ["x64"]"#),
        ]
        .join(",");
        let lock = format!(r#"{{ "lockfileVersion": 3, "packages": {{ {entries} }} }}"#);
        let locked = packages(&lock, &[], &[]).unwrap();
        let kept: Vec<_> = locked
            .packages
            .iter()
            .map(|p| (p.path.as_str(), p.arch))
            .collect();
        assert_eq!(
            kept,
            [
                ("node_modules/arm64", Some(Arch::Aarch64)),
                ("node_modules/both", None),
                ("node_modules/x64", Some(Arch::X86_64)),
            ]
        );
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
