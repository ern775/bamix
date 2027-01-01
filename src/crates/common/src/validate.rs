//! Validation of untrusted `JobSpec`s. Everything that ends up in generated Nix or shell
//! must pass through here or through the escapers in `render`.

use std::collections::BTreeSet;

use anyhow::{Result, bail};

use crate::spec::{JobSpec, NodePackage, ProjectNix, SCHEMA_VERSION, Source, Wheel};

pub const MAX_PACKAGES: usize = 64;
pub const MAX_SCRIPT_BYTES: usize = 64 * 1024;
pub const MAX_URL_LEN: usize = 2048;
pub const MAX_NAME_LEN: usize = 100;
pub const MAX_ENV_VARS: usize = 64;
pub const MAX_ENV_VALUE_BYTES: usize = 4096;
pub const MAX_WHEELS: usize = 2048;
pub const MAX_NODE_PACKAGES: usize = 4096;

pub(crate) fn is_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')
}

/// Nix's base32 alphabet (no `e`, `o`, `u`, `t`).
fn is_nix32_char(c: char) -> bool {
    "0123456789abcdfghijklmnpqrsvwxyz".contains(c)
}

fn is_base64_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=')
}

/// Accepts a sha256 as nix32 (52 chars) or SRI (`sha256-` + 44 base64 chars).
fn is_sha256(s: &str) -> bool {
    if let Some(b64) = s.strip_prefix("sha256-") {
        b64.len() == 44 && b64.chars().all(is_base64_char)
    } else {
        s.len() == 52 && s.chars().all(is_nix32_char)
    }
}

/// Source hashes: sha256 (nix32 or SRI) or sha512 SRI (`sha512-` + 88 base64 chars).
fn is_source_hash(s: &str) -> bool {
    if let Some(b64) = s.strip_prefix("sha512-") {
        b64.len() == 88 && b64.chars().all(is_base64_char)
    } else {
        is_sha256(s)
    }
}

/// A full commit hash: 40 hex digits (SHA-1) or 64 (SHA-256).
pub fn is_git_rev(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.chars().all(|c| c.is_ascii_hexdigit())
}

/// Source URLs must be plain `https://` (no ssh, git, file or local paths).
pub fn check_https_url(url: &str) -> Result<()> {
    if url.len() > MAX_URL_LEN {
        bail!("url too long ({} bytes)", url.len());
    }
    let Some(rest) = url.strip_prefix("https://") else {
        bail!("url must start with https://: {url:?}");
    };
    if rest.is_empty() || rest.chars().any(|c| c.is_whitespace() || c.is_control()) {
        bail!("url contains whitespace/control characters or has no host: {url:?}");
    }
    Ok(())
}

/// A package is a dotted attribute path into pkgs, e.g. `gnumake` or `python3Packages.numpy`.
/// Every segment must start with a letter/underscore so the generated `pkgs.<attr>` is valid Nix.
pub(crate) fn check_package(p: &str) -> Result<()> {
    if p.is_empty() || !p.chars().all(is_ident_char) {
        bail!("invalid package name: {p:?}");
    }
    for seg in p.split('.') {
        let ok = seg
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
        if !ok {
            bail!("invalid package name (bad attribute segment): {p:?}");
        }
    }
    Ok(())
}

/// Env var names must be plain shell identifiers and must not clobber things the build
/// contract or Nix itself relies on.
pub(crate) fn check_env_name(k: &str) -> Result<()> {
    let mut chars = k.chars();
    let first_ok = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
    if !first_ok || !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        bail!("invalid env var name: {k:?}");
    }
    let reserved = matches!(
        k,
        "PATH" | "HOME" | "TMPDIR" | "TMP" | "TEMP" | "PREFIX" | "out" | "src" | "SHELL"
    ) || k.starts_with("NIX_")
        || k.starts_with("LD_");
    if reserved {
        bail!("env var name is reserved: {k:?}");
    }
    Ok(())
}

fn check_wheels(wheels: &[Wheel]) -> Result<()> {
    if wheels.len() > MAX_WHEELS {
        bail!("too many wheels ({} > {MAX_WHEELS})", wheels.len());
    }
    let mut names = BTreeSet::new();
    for w in wheels {
        check_https_url(&w.url)?;
        // it becomes a store path name
        let name = w.file_name();
        if !name.ends_with(".whl")
            || name.len() > 200
            || name.starts_with(['-', '.'])
            || !name.chars().all(|c| is_ident_char(c) || c == '+')
        {
            bail!("invalid wheel file name: {name:?}");
        }
        if w.target().is_none() {
            bail!("wheel is not for CPython on x86_64 or aarch64 Linux: {name}");
        }
        if w.sha256.len() != 64 || !w.sha256.chars().all(|c| c.is_ascii_hexdigit()) {
            bail!("wheel sha256 must be 64 hex digits: {name}");
        }
        if !names.insert(name) {
            bail!("wheel listed twice: {}", w.file_name());
        }
    }
    Ok(())
}

/// `node_modules/<name>`, nested any number of times, where a name may have an `@scope/`.
fn is_node_path(path: &str) -> bool {
    let plain = |s: &str| {
        !s.is_empty() && !s.starts_with('.') && s.chars().all(|c| is_ident_char(c) || c == '~')
    };
    let mut segments = path.split('/');
    loop {
        if segments.next() != Some("node_modules") {
            return false;
        }
        let Some(mut name) = segments.next() else {
            return false;
        };
        if let Some(scope) = name.strip_prefix('@') {
            if !plain(scope) {
                return false;
            }
            name = segments.next().unwrap_or_default();
        }
        if !plain(name) {
            return false;
        }
        if segments.clone().next().is_none() {
            return true;
        }
    }
}

fn check_node_packages<'a>(packages: impl Iterator<Item = &'a NodePackage> + Clone) -> Result<()> {
    let count = packages.clone().count();
    if count > MAX_NODE_PACKAGES {
        bail!("too many node packages ({count} > {MAX_NODE_PACKAGES})");
    }
    let mut paths = BTreeSet::new();
    for p in packages {
        if p.path.len() > 512 || !is_node_path(&p.path) {
            bail!("invalid node package path: {:?}", p.path);
        }
        check_https_url(&p.url)?;
        if !is_source_hash(&p.integrity) {
            bail!("invalid integrity for {}: {:?}", p.path, p.integrity);
        }
        if !paths.insert(&p.path) {
            bail!("node package listed twice: {}", p.path);
        }
    }
    Ok(())
}

fn check_script(what: &str, text: &str) -> Result<()> {
    if text.len() > MAX_SCRIPT_BYTES {
        bail!(
            "{what} script too large ({} > {MAX_SCRIPT_BYTES} bytes)",
            text.len()
        );
    }
    if text.contains('\0') {
        bail!("{what} script contains a NUL byte");
    }
    Ok(())
}

impl JobSpec {
    pub fn validate(&self) -> Result<()> {
        if self.schema_version != SCHEMA_VERSION {
            bail!(
                "unsupported schema_version {} (this build supports {SCHEMA_VERSION})",
                self.schema_version
            );
        }
        if self.name.is_empty()
            || self.name.len() > MAX_NAME_LEN
            || !self.name.chars().all(is_ident_char)
        {
            bail!("invalid job name: {:?}", self.name);
        }
        if self.name.starts_with(['-', '.']) {
            bail!("job name must not start with '-' or '.': {:?}", self.name);
        }

        match &self.nixpkgs {
            Some(_) if self.project_nix == Some(ProjectNix::Flake) => {
                bail!("a flake pins its own nixpkgs; remove `nixpkgs`")
            }
            None if self.project_nix != Some(ProjectNix::Flake) => bail!("`nixpkgs` is missing"),
            Some(pin) if !is_git_rev(&pin.rev) => {
                bail!("nixpkgs rev must be a full hex commit hash")
            }
            Some(pin) if !is_sha256(&pin.sha256) => {
                bail!("nixpkgs sha256 must be nix32 (52 chars) or SRI (sha256-...)")
            }
            _ => {}
        }

        match &self.src {
            Source::Git { url, rev, hash } => {
                check_https_url(url)?;
                if !is_git_rev(rev) {
                    bail!("git rev must be a full hex commit hash");
                }
                if !is_source_hash(hash) {
                    bail!("invalid source hash: {hash:?}");
                }
            }
            Source::Tarball { url, hash } => {
                check_https_url(url)?;
                if !is_source_hash(hash) {
                    bail!("invalid source hash: {hash:?}");
                }
            }
        }

        if let Some(kind) = self.project_nix {
            self.validate_project_nix(kind)?;
        }

        if self.cargo_vendor && !matches!(self.src, Source::Git { .. }) {
            bail!("cargo_vendor needs a git source");
        }

        if !self.cargo_vendor && !self.cargo_git_hashes.is_empty() {
            bail!("cargo_git_hashes needs cargo_vendor");
        }
        for (krate, hash) in &self.cargo_git_hashes {
            if !krate.chars().all(|c| is_ident_char(c) || c == '+') {
                bail!("invalid crate in cargo_git_hashes: {krate:?}");
            }
            if !is_source_hash(hash) {
                bail!("invalid hash for {krate}: {hash:?}");
            }
        }

        if let Some(hash) = &self.go_vendor_hash
            && !is_sha256(hash)
        {
            bail!("invalid go_vendor_hash: {hash:?}");
        }

        check_wheels(&self.python_wheels)?;
        check_node_packages(self.node_packages.iter().chain(&self.node_dev_packages))?;

        let n_pkgs = self.native_build_inputs.len() + self.build_inputs.len();
        if n_pkgs > MAX_PACKAGES {
            bail!("too many packages ({n_pkgs} > {MAX_PACKAGES})");
        }
        for p in self.native_build_inputs.iter().chain(&self.build_inputs) {
            check_package(p)?;
        }

        if self.env.len() > MAX_ENV_VARS {
            bail!("too many env vars ({} > {MAX_ENV_VARS})", self.env.len());
        }
        for (k, v) in &self.env {
            check_env_name(k)?;
            if v.len() > MAX_ENV_VALUE_BYTES || v.contains('\0') {
                bail!("env var {k:?} has an invalid or oversized value");
            }
        }

        for (what, text) in [
            ("configure", &self.configure),
            ("build", &self.build),
            ("check", &self.check),
            ("install", &self.install),
        ] {
            check_script(what, text)?;
        }
        Ok(())
    }

    fn validate_project_nix(&self, kind: ProjectNix) -> Result<()> {
        let Source::Git { url, hash, .. } = &self.src else {
            bail!("project_nix needs a git source");
        };
        if kind == ProjectNix::Default && !hash.starts_with("sha") {
            bail!("default.nix needs an SRI source hash");
        }
        // they would become parameters of the flake reference
        if kind == ProjectNix::Flake && url.contains(['?', '#']) {
            bail!("a flake url must not contain '?' or '#': {url:?}");
        }
        let extra = !self.native_build_inputs.is_empty()
            || !self.build_inputs.is_empty()
            || self.cargo_vendor
            || self.go_vendor_hash.is_some()
            || !self.python_wheels.is_empty()
            || !self.node_packages.is_empty()
            || !self.node_dev_packages.is_empty()
            || !self.env.is_empty()
            || [&self.configure, &self.build, &self.check, &self.install]
                .iter()
                .any(|s| !s.is_empty());
        if extra {
            bail!(
                "project_nix builds the project as it is; remove the dependencies, env and steps"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::hello;

    #[test]
    fn hello_c_is_valid() {
        hello().validate().unwrap();
    }

    #[test]
    fn rejects_bad_package() {
        let mut s = hello();
        s.native_build_inputs.push("foo; evil".into());
        assert!(s.validate().is_err());
        let mut s = hello();
        s.build_inputs.push("a..b".into());
        assert!(s.validate().is_err());
    }

    #[test]
    fn rejects_bad_nixpkgs_rev_and_hash() {
        let mut s = hello();
        s.nixpkgs.as_mut().unwrap().rev = "main".into();
        assert!(s.validate().is_err());
        let mut s = hello();
        s.nixpkgs.as_mut().unwrap().rev = "abc123".into(); // hex but not a full commit
        assert!(s.validate().is_err());
        let mut s = hello();
        s.nixpkgs.as_mut().unwrap().sha256 = "not-a-hash".into();
        assert!(s.validate().is_err());
    }

    #[test]
    fn rejects_non_https_urls() {
        for bad in [
            "http://example.com/x.git",
            "file:///etc/passwd",
            "git@github.com:a/b.git",
            "https://",
            "https://exa mple.com/x",
        ] {
            let mut s = hello();
            if let Source::Git { url, .. } = &mut s.src {
                *url = bad.into();
            }
            assert!(s.validate().is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn rejects_bad_source_hash_and_rev() {
        let mut s = hello();
        if let Source::Git { hash, .. } = &mut s.src {
            *hash = "sha256-tooshort".into();
        }
        assert!(s.validate().is_err());
        let mut s = hello();
        if let Source::Git { rev, .. } = &mut s.src {
            *rev = "HEAD".into();
        }
        assert!(s.validate().is_err());
    }

    #[test]
    fn wheels_need_a_plain_file_name_and_a_hex_hash() {
        let wheel = |url: &str, sha256: String| Wheel {
            url: url.into(),
            sha256,
        };
        let url = "https://example.com/a-1.0%2Bx-py3-none-any.whl";
        let good = wheel(url, "a".repeat(64));
        assert_eq!(good.file_name(), "a-1.0+x-py3-none-any.whl");
        let mut s = hello();
        s.python_wheels = vec![good.clone()];
        s.validate().unwrap();

        for bad in [
            wheel("http://example.com/a.whl", "a".repeat(64)),
            wheel("https://example.com/a.tar.gz", "a".repeat(64)),
            wheel("https://example.com/a%20b.whl", "a".repeat(64)),
            wheel("https://example.com/.whl", "a".repeat(64)),
            wheel(url, "a".repeat(63)),
            wheel(
                "https://example.com/a-1.0-cp312-cp312-win_amd64.whl",
                "a".repeat(64),
            ),
        ] {
            s.python_wheels = vec![bad.clone()];
            assert!(s.validate().is_err(), "accepted {bad:?}");
        }
        s.python_wheels = vec![good.clone(), good];
        assert!(s.validate().is_err());
    }

    #[test]
    fn node_packages_stay_inside_node_modules() {
        let package = |path: &str| NodePackage {
            path: path.into(),
            url: "https://example.com/a.tgz".into(),
            integrity: format!("sha512-{}", "a".repeat(88)),
            arch: None,
        };
        let mut s = hello();
        s.node_packages = vec![
            package("node_modules/a"),
            package("node_modules/@s/b/node_modules/JSONStream"),
        ];
        s.validate().unwrap();

        for bad in [
            "a",
            "node_modules",
            "node_modules/..",
            "node_modules/a/..",
            "node_modules/a/b",
            "node_modules/@s",
            "node_modules//a",
            "node_modules/a b",
            "/node_modules/a",
        ] {
            s.node_packages = vec![package(bad)];
            assert!(s.validate().is_err(), "accepted {bad:?}");
        }
        s.node_packages = vec![package("node_modules/a"), package("node_modules/a")];
        assert!(s.validate().is_err());

        s.node_packages = vec![package("node_modules/a")];
        s.node_dev_packages = vec![package("node_modules/a")];
        assert!(s.validate().is_err());
        s.node_dev_packages = vec![package("node_modules/..")];
        assert!(s.validate().is_err());
    }

    #[test]
    fn package_attr_paths() {
        for ok in ["gnumake", "python3Packages.numpy", "_7zz", "gcc-unwrapped"] {
            check_package(ok).unwrap();
        }
        for bad in [
            "", ".foo", "foo.", "a..b", "1abc", "a.1b", "-x", "a b", "a;b",
        ] {
            assert!(check_package(bad).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn env_names() {
        for ok in ["CFLAGS", "_x", "MY_VAR2"] {
            check_env_name(ok).unwrap();
        }
        for bad in [
            "",
            "1A",
            "A-B",
            "A B",
            "A=B",
            "PATH",
            "out",
            "PREFIX",
            "NIX_BUILD_CORES",
            "LD_PRELOAD",
            "A;rm",
        ] {
            assert!(check_env_name(bad).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn enforces_size_limits() {
        let mut s = hello();
        s.build = "x".repeat(MAX_SCRIPT_BYTES + 1);
        assert!(s.validate().is_err());
        let mut s = hello();
        s.native_build_inputs = (0..=MAX_PACKAGES).map(|i| format!("p{i}")).collect();
        assert!(s.validate().is_err());
        let mut s = hello();
        s.install = "make\0install".into();
        assert!(s.validate().is_err());
        let mut s = hello();
        s.env
            .insert("BIG".into(), "x".repeat(MAX_ENV_VALUE_BYTES + 1));
        assert!(s.validate().is_err());
    }

    #[test]
    fn rejects_unknown_schema_version() {
        let mut s = hello();
        s.schema_version = 2;
        assert!(s.validate().is_err());
    }
}
