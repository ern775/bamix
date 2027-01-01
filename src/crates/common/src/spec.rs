//! The job specification: a declarative, data-only description of a build.

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// Current (and only) accepted spec schema version.
pub const SCHEMA_VERSION: u32 = 1;

fn default_schema_version() -> u32 {
    SCHEMA_VERSION
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NixpkgsPin {
    pub rev: String,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Source {
    Git {
        url: String,
        rev: String,
        hash: String,
    },
    Tarball {
        url: String,
        hash: String,
    },
}

/// A wheel from a package index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Wheel {
    pub url: String,
    /// Hex, as lock files record it.
    pub sha256: String,
}

impl Wheel {
    /// The last segment of the url, which pip reads the version and platform from.
    pub fn file_name(&self) -> String {
        let last = self.url.rsplit('/').next().unwrap_or_default();
        last.replace("%2B", "+").replace("%2b", "+")
    }

    /// Read from the tags in the file name. `None` if no CPython 3 on x86_64 or aarch64 Linux
    /// with glibc can install it.
    pub fn target(&self) -> Option<Target> {
        let name = self.file_name();
        let mut tags = name.strip_suffix(".whl")?.rsplit('-');
        let (platform, abi, python) = (tags.next()?, tags.next()?, tags.next()?);
        if platform == "any" {
            return (abi == "none").then_some(Target {
                arch: None,
                python: PythonTag::Any,
            });
        }
        let arch = platform
            .split('.')
            .filter(|p| p.starts_with("manylinux"))
            .find_map(|p| {
                if p.ends_with("_x86_64") {
                    Some(Arch::X86_64)
                } else {
                    p.ends_with("_aarch64").then_some(Arch::Aarch64)
                }
            })?;
        let minor = python
            .split('.')
            .filter_map(|t| t.strip_prefix("cp3")?.parse().ok())
            .min();
        let python = if abi.split('.').any(|a| a == "abi3") {
            PythonTag::AtLeast(minor?)
        } else if abi == "none" && python.split('.').any(|t| t == "py3") {
            PythonTag::Any
        } else if abi == "none" || abi == python {
            PythonTag::Only(minor?)
        } else {
            return None;
        };
        Some(Target {
            arch: Some(arch),
            python,
        })
    }
}

/// The builders a wheel can be installed on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target {
    /// `None` for a wheel without compiled code.
    pub arch: Option<Arch>,
    pub python: PythonTag,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Arch {
    X86_64,
    Aarch64,
}

/// Minor versions of CPython 3.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PythonTag {
    Any,
    Only(u32),
    AtLeast(u32),
}

/// A dependency from a `package-lock.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodePackage {
    /// Where it is installed in the project, e.g. `node_modules/a/node_modules/b`.
    pub path: String,
    pub url: String,
    /// SRI, as lock files record it.
    pub integrity: String,
    /// The only builders that need it; `None` for all of them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<Arch>,
}

/// The project's own Nix file, built instead of a derivation made by bamix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProjectNix {
    /// `flake.nix`, with the inputs locked by the project's `flake.lock`.
    Flake,
    /// `default.nix`, with `<nixpkgs>` being the pinned nixpkgs.
    Default,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobSpec {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub name: String,
    /// Not used by a flake, which pins its own inputs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nixpkgs: Option<NixpkgsPin>,
    pub src: Source,
    /// If set, none of the fields below apply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_nix: Option<ProjectNix>,
    /// Tools that run on the build machine (compilers, cmake, pkg-config): `nativeBuildInputs`.
    #[serde(default)]
    pub native_build_inputs: Vec<String>,
    /// Libraries linked into the result (openssl, zlib): `buildInputs`.
    #[serde(default)]
    pub build_inputs: Vec<String>,
    /// Fetch the crates listed in the source's `Cargo.lock` so cargo can build offline.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cargo_vendor: bool,
    /// Hashes of the git dependencies in `Cargo.lock`, keyed by `<name>-<version>` of one
    /// crate per commit.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub cargo_git_hashes: BTreeMap<String, String>,
    /// Hash of the vendored Go modules, which the build finds in `$goModules`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub go_vendor_hash: Option<String>,
    /// Python dependencies, which the build finds in `$pythonWheels`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub python_wheels: Vec<Wheel>,
    /// Node dependencies, which the build finds in `$nodePackages` as `<path>.tgz`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub node_packages: Vec<NodePackage>,
    /// Only the build needs these; it finds them in `$nodeDevPackages`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub node_dev_packages: Vec<NodePackage>,
    /// Extra environment variables exported before every phase script.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub configure: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub build: String,
    /// If non-empty, runs as the check phase.
    #[serde(default)]
    pub check: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub install: String,
}

impl JobSpec {
    /// Parse a spec from YAML text (does not validate; `render` / `validate` do).
    pub fn from_yaml(text: &str) -> Result<Self> {
        serde_saphyr::from_str(text).context("failed to parse job spec YAML")
    }

    /// Serialize to YAML (round-trips through `from_yaml`).
    pub fn to_yaml(&self) -> Result<String> {
        serde_saphyr::to_string(self).context("failed to serialize job spec")
    }

    pub fn from_path(path: &std::path::Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        Self::from_yaml(&text)
    }
}
