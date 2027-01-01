//! Renders a validated `JobSpec` into `default.nix` plus phase scripts.
//!
//! Strings embedded in Nix go through `nix_string` and env values embedded in shell through
//! `shell_quote`. User scripts are read from files with `builtins.readFile` and never
//! spliced into the Nix source.

use std::path::Path;

use anyhow::{Context, Result};

use crate::spec::{
    Arch, JobSpec, NixpkgsPin, NodePackage, ProjectNix, PythonTag, Source, Target, Wheel,
};

pub(crate) fn nix_string(s: &str) -> String {
    let mut out = String::from("\"");
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '$' if chars.peek() == Some(&'{') => out.push_str("\\$"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

/// POSIX single-quote escaping.
pub(crate) fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

#[derive(Debug, Clone)]
enum Kind {
    /// The derivation bamix writes, with its phase scripts.
    Generated,
    DefaultNix {
        nixpkgs: String,
    },
    Flake {
        reference: String,
    },
}

#[derive(Debug, Clone)]
pub struct RenderedJob {
    kind: Kind,
    /// Empty for a flake.
    pub default_nix: String,
    pub build_sh: String,
    pub install_sh: String,
    pub configure_sh: Option<String>,
    pub check_sh: Option<String>,
}

impl RenderedJob {
    pub fn write_to(&self, dir: &std::path::Path) -> Result<()> {
        std::fs::create_dir_all(dir)?;
        match &self.kind {
            Kind::Generated => {}
            Kind::DefaultNix { .. } => {
                return Ok(std::fs::write(dir.join("default.nix"), &self.default_nix)?);
            }
            Kind::Flake { reference } => {
                return Ok(std::fs::write(dir.join("flake-ref"), reference)?);
            }
        }
        std::fs::write(dir.join("default.nix"), &self.default_nix)?;
        std::fs::write(dir.join("build.sh"), &self.build_sh)?;
        std::fs::write(dir.join("install.sh"), &self.install_sh)?;
        if let Some(s) = &self.configure_sh {
            std::fs::write(dir.join("configure.sh"), s)?;
        }
        if let Some(s) = &self.check_sh {
            std::fs::write(dir.join("check.sh"), s)?;
        }
        Ok(())
    }

    /// Expression for the store path `build_args` needs as `<nixpkgs>`. Restricted mode in
    /// newer nix refuses a search path entry that is a url.
    pub fn nixpkgs_expr(&self) -> Option<&str> {
        match &self.kind {
            Kind::DefaultNix { nixpkgs } => Some(nixpkgs),
            _ => None,
        }
    }

    /// Arguments that make `nix build` build the job written to `dir`.
    ///
    /// A project's own Nix code is untrusted and evaluated outside the sandbox, so it must
    /// not be able to read files of this machine.
    pub fn build_args(&self, dir: &Path, nixpkgs: Option<&str>) -> Vec<String> {
        let file = dir.join("default.nix").to_string_lossy().into_owned();
        let args: &[&str] = match &self.kind {
            Kind::Generated => &["-f", &file],
            Kind::DefaultNix { .. } => &[
                "--option",
                "restrict-eval",
                "true",
                "--option",
                "nix-path",
                "",
                "--option",
                "allowed-uris",
                "https: git+https:",
                "-I",
                &format!("nixpkgs={}", nixpkgs.unwrap_or_default()),
                "-I",
                &format!("bamix-job={}", dir.display()),
                "-f",
                &file,
            ],
            // an unlocked input could be a `path:` to any file, so the lock must be complete
            Kind::Flake { reference } => &[
                "--extra-experimental-features",
                "flakes",
                "--option",
                "accept-flake-config",
                "false",
                "--no-update-lock-file",
                reference,
            ],
        };
        args.iter().map(|a| a.to_string()).collect()
    }
}

fn nixpkgs_url(pin: &NixpkgsPin) -> String {
    format!(
        "https://github.com/NixOS/nixpkgs/archive/{}.tar.gz",
        pin.rev
    )
}

fn render_project(spec: &JobSpec, project: ProjectNix) -> Result<RenderedJob> {
    let Source::Git { url, rev, hash } = &spec.src else {
        anyhow::bail!("project_nix needs a git source");
    };
    let (kind, default_nix) = match project {
        ProjectNix::Flake => {
            // no narHash: newer nix passes it on to git as part of the url
            let reference = format!("git+{url}?rev={rev}&allRefs=1");
            (Kind::Flake { reference }, String::new())
        }
        ProjectNix::Default => {
            let pin = spec.nixpkgs.as_ref().context("`nixpkgs` is missing")?;
            let default_nix = format!(
                "let\n  src = builtins.fetchGit {{\n    url = {};\n    rev = {};\n    \
                 allRefs = true;\n  }};\nin\nassert src.narHash == {};\nimport src.outPath\n",
                nix_string(url),
                nix_string(rev),
                nix_string(hash)
            );
            let nixpkgs = format!(
                "builtins.fetchTarball {{ url = {}; sha256 = {}; }}",
                nix_string(&nixpkgs_url(pin)),
                nix_string(&pin.sha256)
            );
            (Kind::DefaultNix { nixpkgs }, default_nix)
        }
    };
    Ok(RenderedJob {
        kind,
        default_nix,
        build_sh: String::new(),
        install_sh: String::new(),
        configure_sh: None,
        check_sh: None,
    })
}

fn pkg_list(pkgs: &[String]) -> String {
    pkgs.iter()
        .map(|p| format!("pkgs.{p}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn arch_condition(arch: Arch) -> &'static str {
    match arch {
        Arch::X86_64 => "pkgs.stdenv.hostPlatform.isx86_64",
        Arch::Aarch64 => "pkgs.stdenv.hostPlatform.isAarch64",
    }
}

/// The Nix condition under which the builder can install a wheel of `target`.
fn wheel_condition(target: Target) -> Option<String> {
    let arch = target.arch.map(|a| arch_condition(a).to_string());
    let python = match target.python {
        PythonTag::Any => None,
        PythonTag::Only(m) => Some(format!("pkgs.python3.pythonVersion == \"3.{m}\"")),
        PythonTag::AtLeast(m) => Some(format!(
            "pkgs.lib.versionAtLeast pkgs.python3.pythonVersion \"3.{m}\""
        )),
    };
    let parts: Vec<String> = [arch, python].into_iter().flatten().collect();
    (!parts.is_empty()).then(|| parts.join(" && "))
}

/// `linkFarm` only links, and so only fetches, the wheels that the filter keeps.
fn python_wheels(wheels: &[Wheel]) -> String {
    if wheels.is_empty() {
        return String::new();
    }
    let entries: String = wheels
        .iter()
        .map(|w| {
            let name = nix_string(&w.file_name());
            let fits = w
                .target()
                .and_then(wheel_condition)
                .map_or_else(String::new, |c| format!("      fits = {c};\n"));
            format!(
                "    {{\n      name = {name};\n{fits}      path = pkgs.fetchurl {{\n        \
                 name = {name};\n        url = {};\n        sha256 = {};\n      }};\n    }}\n",
                nix_string(&w.url),
                nix_string(&w.sha256)
            )
        })
        .collect();
    format!(
        "  pythonWheels = pkgs.linkFarm \"python-wheels\" (builtins.filter (w: w.fits or true) [\n\
         {entries}  ]);\n"
    )
}

/// The url's last segment as a store name, which the build log shows.
fn fetch_name(url: &str) -> String {
    let last = url.rsplit('/').next().unwrap_or_default();
    let name: String = last
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "+-._?=".contains(c) {
                c
            } else {
                '-'
            }
        })
        .take(200)
        .collect();
    let name = name.trim_start_matches('.');
    if name.is_empty() {
        "package.tgz".into()
    } else {
        name.into()
    }
}

/// The `.tgz` suffix keeps a package from being in the way of the ones nested inside it.
fn node_packages(var: &str, dir: &str, packages: &[NodePackage]) -> String {
    if packages.is_empty() {
        return String::new();
    }
    let entries: String = packages
        .iter()
        .map(|p| {
            let fits = p.arch.map_or_else(String::new, |a| {
                format!("      fits = {};\n", arch_condition(a))
            });
            format!(
                "    {{\n      name = {};\n{fits}      path = pkgs.fetchurl {{\n        \
                 name = {};\n        url = {};\n        hash = {};\n      }};\n    }}\n",
                nix_string(&format!("{}.tgz", p.path)),
                nix_string(&fetch_name(&p.url)),
                nix_string(&p.url),
                nix_string(&p.integrity)
            )
        })
        .collect();
    format!(
        "  {var} = pkgs.linkFarm \"{dir}\" (builtins.filter (p: p.fits or true) [\n{entries}  ]);\n"
    )
}

pub fn render(spec: &JobSpec) -> Result<RenderedJob> {
    spec.validate()?;
    if let Some(project) = spec.project_nix {
        return render_project(spec, project);
    }
    let pin = spec.nixpkgs.as_ref().context("`nixpkgs` is missing")?;

    let src_expr = match &spec.src {
        Source::Git { url, rev, hash } => format!(
            "pkgs.fetchgit {{\n    url = {};\n    rev = {};\n    hash = {};\n  }}",
            nix_string(url),
            nix_string(rev),
            nix_string(hash)
        ),
        Source::Tarball { url, hash } => format!(
            "pkgs.fetchurl {{\n    url = {};\n    hash = {};\n  }}",
            nix_string(url),
            nix_string(hash)
        ),
    };

    // Env goes into the scripts, not into derivation attributes: an attribute named e.g.
    // `__noChroot` would otherwise let a spec switch off the sandbox.
    let env_prefix: String = spec
        .env
        .iter()
        .map(|(k, v)| format!("export {k}={}\n", shell_quote(v)))
        .collect();
    let with_env = |script: &str| format!("{env_prefix}{script}");

    let configure_sh = (!spec.configure.trim().is_empty()).then(|| with_env(&spec.configure));
    let check_sh = (!spec.check.trim().is_empty()).then(|| with_env(&spec.check));

    let mut phases = String::new();
    if configure_sh.is_some() {
        phases.push_str("  configurePhase = builtins.readFile ./configure.sh;\n");
    }
    phases.push_str("  buildPhase = builtins.readFile ./build.sh;\n");
    if check_sh.is_some() {
        phases.push_str("  doCheck = true;\n  checkPhase = builtins.readFile ./check.sh;\n");
    }
    phases.push_str("  installPhase = builtins.readFile ./install.sh;\n");

    // Nix reads the lock file while evaluating, outside the sandbox, so a symlink could make
    // it read any file on the builder.
    let output_hashes: String = spec
        .cargo_git_hashes
        .iter()
        .map(|(k, v)| format!("      {} = {};\n", nix_string(k), nix_string(v)))
        .collect();
    let cargo_deps = if spec.cargo_vendor {
        let hashes = if output_hashes.is_empty() {
            String::new()
        } else {
            format!("    outputHashes = {{\n{output_hashes}    }};\n")
        };
        format!(
            r#"  cargoDeps = pkgs.rustPlatform.importCargoLock {{
    lockFile =
      assert builtins.readFileType "${{src}}/Cargo.lock" == "regular";
      "${{src}}/Cargo.lock";
{hashes}  }};
"#
        )
    } else {
        String::new()
    };

    let go_modules = spec
        .go_vendor_hash
        .as_ref()
        .map_or_else(String::new, |hash| {
            format!(
                "  goModules = (pkgs.buildGoModule {{\n    name = {};\n    inherit src;\n    \
             vendorHash = {};\n  }}).goModules;\n",
                nix_string(&spec.name),
                nix_string(hash)
            )
        });

    let python_wheels = python_wheels(&spec.python_wheels);
    let node_packages = node_packages("nodePackages", "node-packages", &spec.node_packages)
        + &node_packages(
            "nodeDevPackages",
            "node-dev-packages",
            &spec.node_dev_packages,
        );

    // stripping can corrupt the binaries that wheels and platform packages ship
    let compiled = spec
        .python_wheels
        .iter()
        .any(|w| w.target().is_some_and(|t| t.arch.is_some()))
        || spec.node_packages.iter().any(|p| p.arch.is_some());
    let strip = if compiled {
        "  dontStrip = true;\n"
    } else {
        ""
    };

    let default_nix = format!(
        r#"let
  pkgs = import (builtins.fetchTarball {{
    url = {nixpkgs_url};
    sha256 = {nixpkgs_sha};
  }}) {{}};
  src = {src_expr};
in
pkgs.stdenv.mkDerivation {{
  name = {name};
  inherit src;
{cargo_deps}{go_modules}{python_wheels}{node_packages}{strip}  nativeBuildInputs = [ {native} ];
  buildInputs = [ {build} ];
  PREFIX = placeholder "out";
{phases}}}
"#,
        nixpkgs_url = nix_string(&nixpkgs_url(pin)),
        nixpkgs_sha = nix_string(&pin.sha256),
        name = nix_string(&spec.name),
        native = pkg_list(&spec.native_build_inputs),
        build = pkg_list(&spec.build_inputs),
    );

    Ok(RenderedJob {
        kind: Kind::Generated,
        default_nix,
        build_sh: with_env(&spec.build),
        install_sh: with_env(&spec.install),
        configure_sh,
        check_sh,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::hello;

    #[test]
    fn renders_hello_c() {
        let out = render(&hello()).unwrap();
        assert!(
            out.default_nix
                .contains("d1bb09c5cab53abf9fd79bcd524671aaf79da68a")
        );
        assert!(
            out.default_nix
                .contains("nativeBuildInputs = [ pkgs.gnumake ];")
        );
        assert!(out.default_nix.contains("buildInputs = [  ];"));
        assert!(!out.default_nix.contains("configurePhase"));
        assert!(!out.default_nix.contains("doCheck"));
        assert_eq!(out.install_sh.trim(), "make install");
        assert!(out.configure_sh.is_none() && out.check_sh.is_none());
    }

    #[test]
    fn renders_optional_phases_and_inputs() {
        let mut s = hello();
        s.build_inputs = vec!["zlib".into(), "openssl".into()];
        s.configure = "./configure --prefix=$PREFIX".into();
        s.check = "make test".into();
        let out = render(&s).unwrap();
        assert!(
            out.default_nix
                .contains("buildInputs = [ pkgs.zlib pkgs.openssl ];")
        );
        assert!(
            out.default_nix
                .contains("configurePhase = builtins.readFile ./configure.sh;")
        );
        assert!(out.default_nix.contains("doCheck = true;"));
        assert_eq!(
            out.configure_sh.as_deref(),
            Some("./configure --prefix=$PREFIX")
        );
        assert_eq!(out.check_sh.as_deref(), Some("make test"));
    }

    #[test]
    fn env_is_exported_in_scripts_never_in_nix() {
        let mut s = hello();
        s.env
            .insert("CFLAGS".into(), "-O2 -DNAME='x y'; rm -rf /".into());
        let out = render(&s).unwrap();
        assert!(!out.default_nix.contains("CFLAGS"));
        assert!(
            out.build_sh
                .starts_with("export CFLAGS='-O2 -DNAME='\\''x y'\\''; rm -rf /'\n")
        );
        assert!(out.install_sh.starts_with("export CFLAGS="));
        // `__noChroot` is a valid shell identifier. As an exported variable it does nothing;
        // as a derivation attribute it would turn the sandbox off.
        s.env.insert("__noChroot".into(), "1".into());
        let out = render(&s).unwrap();
        assert!(!out.default_nix.contains("__noChroot"));
    }

    #[test]
    fn cargo_vendor_reads_the_lock_file_from_the_source() {
        let mut s = hello();
        assert!(!render(&s).unwrap().default_nix.contains("cargoDeps"));
        assert!(!s.to_yaml().unwrap().contains("cargo_vendor"));
        s.cargo_vendor = true;
        let nix = render(&s).unwrap().default_nix;
        assert!(nix.contains("importCargoLock"), "{nix}");
        assert!(nix.contains(r#"readFileType "${src}/Cargo.lock" == "regular""#));

        assert!(!nix.contains("outputHashes"), "{nix}");
        let hash = "sha256-S9W/Quh7StBSLx7ofSaGPcOCOSoqHdm/bGnfEHAE/bk=";
        s.cargo_git_hashes.insert("a-1.0.0+x".into(), hash.into());
        let nix = render(&s).unwrap().default_nix;
        assert!(
            nix.contains(&format!(r#""a-1.0.0+x" = "{hash}";"#)),
            "{nix}"
        );

        s.src = Source::Tarball {
            url: "https://example.com/a.tar.gz".into(),
            hash: hash.into(),
        };
        assert!(render(&s).is_err());
    }

    #[test]
    fn go_vendor_hash_adds_the_modules_derivation() {
        let mut s = hello();
        assert!(!render(&s).unwrap().default_nix.contains("goModules"));
        assert!(!s.to_yaml().unwrap().contains("go_vendor_hash"));
        let hash = "sha256-S9W/Quh7StBSLx7ofSaGPcOCOSoqHdm/bGnfEHAE/bk=";
        s.go_vendor_hash = Some(hash.into());
        let nix = render(&s).unwrap().default_nix;
        assert!(nix.contains("pkgs.buildGoModule"), "{nix}");
        assert!(nix.contains(&format!("vendorHash = \"{hash}\";")), "{nix}");

        s.go_vendor_hash = Some("\"; evil".into());
        assert!(render(&s).is_err());
    }

    #[test]
    fn python_wheels_are_fetched_into_one_directory() {
        let mut s = hello();
        assert!(!render(&s).unwrap().default_nix.contains("pythonWheels"));
        assert!(!s.to_yaml().unwrap().contains("python_wheels"));
        s.python_wheels = vec![crate::Wheel {
            url: "https://example.com/a-1.0-py3-none-any.whl".into(),
            sha256: "a".repeat(64),
        }];
        let nix = render(&s).unwrap().default_nix;
        assert!(nix.contains("pythonWheels = pkgs.linkFarm"), "{nix}");
        assert!(nix.contains(r#"name = "a-1.0-py3-none-any.whl";"#), "{nix}");
    }

    #[test]
    fn node_packages_are_fetched_by_their_integrity() {
        let mut s = hello();
        assert!(!render(&s).unwrap().default_nix.contains("nodePackages"));
        assert!(!s.to_yaml().unwrap().contains("node_packages"));
        let integrity = format!("sha512-{}", "a".repeat(88));
        s.node_packages = vec![crate::NodePackage {
            path: "node_modules/@s/a".into(),
            url: "https://example.com/a.tgz".into(),
            integrity: integrity.clone(),
            arch: None,
        }];
        let nix = render(&s).unwrap().default_nix;
        assert!(
            nix.contains("nodePackages = pkgs.linkFarm") && nix.contains(&integrity),
            "{nix}"
        );
        assert!(nix.contains(r#"name = "node_modules/@s/a.tgz";"#), "{nix}");
        assert!(!nix.contains("nodeDevPackages"), "{nix}");
        assert!(nix.contains(r#"name = "a.tgz";"#), "{nix}");
        assert_eq!(fetch_name("https://example.com/.a%20b.tgz"), "a-20b.tgz");
        assert_eq!(fetch_name("https://example.com/"), "package.tgz");

        s.node_dev_packages = std::mem::take(&mut s.node_packages);
        let nix = render(&s).unwrap().default_nix;
        assert!(nix.contains("nodeDevPackages = pkgs.linkFarm"), "{nix}");
        assert!(!nix.contains("nodePackages ="), "{nix}");
    }

    #[test]
    fn node_platform_packages_are_fetched_only_where_they_fit() {
        let mut s = hello();
        let package = |path: &str, arch| crate::NodePackage {
            path: path.into(),
            url: "https://example.com/a.tgz".into(),
            integrity: format!("sha512-{}==", "A".repeat(86)),
            arch,
        };
        s.node_dev_packages = vec![package("node_modules/a", Some(Arch::Aarch64))];
        let nix = render(&s).unwrap().default_nix;
        assert!(
            nix.contains("fits = pkgs.stdenv.hostPlatform.isAarch64;"),
            "{nix}"
        );
        assert!(!nix.contains("dontStrip"), "{nix}");
        assert!(s.to_yaml().unwrap().contains("arch: aarch64"));

        s.node_packages = vec![package("node_modules/b", Some(Arch::X86_64))];
        s.python_wheels = vec![Wheel {
            url: "https://example.com/c-1-cp312-cp312-manylinux_2_17_x86_64.whl".into(),
            sha256: "a".repeat(64),
        }];
        let nix = render(&s).unwrap().default_nix;
        assert_eq!(nix.matches("dontStrip").count(), 1, "{nix}");
    }

    fn project(kind: ProjectNix) -> JobSpec {
        let mut s = hello();
        s.project_nix = Some(kind);
        s.native_build_inputs.clear();
        s.build.clear();
        s.install.clear();
        if kind == ProjectNix::Flake {
            s.nixpkgs = None;
        }
        s
    }

    #[test]
    fn compiled_wheels_are_selected_for_the_builder() {
        let wheel = |tags: &str| crate::Wheel {
            url: format!("https://example.com/a-1.0-{tags}.whl"),
            sha256: "a".repeat(64),
        };
        let mut s = hello();
        s.python_wheels = vec![wheel("py3-none-any")];
        let nix = render(&s).unwrap().default_nix;
        assert!(
            !nix.contains("fits =") && !nix.contains("dontStrip"),
            "{nix}"
        );

        s.python_wheels = vec![
            wheel("cp313-cp313-manylinux2014_x86_64.manylinux_2_17_x86_64"),
            wheel("cp39-abi3-manylinux_2_28_aarch64"),
            wheel("py3-none-manylinux_2_17_x86_64"),
        ];
        let nix = render(&s).unwrap().default_nix;
        for fits in [
            r#"fits = pkgs.stdenv.hostPlatform.isx86_64 && pkgs.python3.pythonVersion == "3.13";"#,
            r#"fits = pkgs.stdenv.hostPlatform.isAarch64 && pkgs.lib.versionAtLeast pkgs.python3.pythonVersion "3.9";"#,
            "fits = pkgs.stdenv.hostPlatform.isx86_64;",
            "dontStrip = true;",
        ] {
            assert!(nix.contains(fits), "{nix}");
        }
    }

    #[test]
    fn default_nix_is_evaluated_restricted() {
        let out = render(&project(ProjectNix::Default)).unwrap();
        assert!(out.default_nix.contains("builtins.fetchGit"));
        assert!(out.default_nix.contains("assert src.narHash == \"sha256-"));
        assert!(!out.default_nix.contains("mkDerivation"));
        assert!(out.nixpkgs_expr().unwrap().contains("sha256 = "));
        let args = out.build_args(Path::new("/job"), Some("/nix/store/x-source"));
        assert!(args.join(" ").contains("--option restrict-eval true"));
        assert!(args.iter().any(|a| a == "nixpkgs=/nix/store/x-source"));
        assert!(args.iter().any(|a| a == "bamix-job=/job"));
        // newer nix checks fetchGit under the second scheme
        assert!(args.iter().any(|a| a == "https: git+https:"));
    }

    #[test]
    fn flake_is_built_from_its_locked_reference() {
        let spec = project(ProjectNix::Flake);
        assert!(!spec.to_yaml().unwrap().contains("nixpkgs"));
        let args = render(&spec).unwrap().build_args(Path::new("/job"), None);
        assert!(args.iter().any(|a| a == "--no-update-lock-file"));
        // nix 2.18 lets this one override the refusal above
        assert!(!args.iter().any(|a| a == "--no-write-lock-file"));
        let reference = args.last().unwrap();
        assert!(reference.starts_with("git+https://"), "{reference}");
        assert!(reference.ends_with("&allRefs=1"), "{reference}");
        assert!(!args.iter().any(|a| a == "--impure" || a == "-f"));
    }

    #[test]
    fn project_nix_takes_no_steps_or_dependencies() {
        for kind in [ProjectNix::Flake, ProjectNix::Default] {
            let mut s = project(kind);
            s.build = "make".into();
            assert!(render(&s).is_err());
            let mut s = project(kind);
            s.build_inputs = vec!["zlib".into()];
            assert!(render(&s).is_err());
        }
        let mut s = project(ProjectNix::Flake);
        s.nixpkgs = hello().nixpkgs;
        assert!(render(&s).is_err());
    }

    #[test]
    fn rejects_invalid_spec() {
        let mut s = hello();
        s.native_build_inputs.push("foo; evil".into());
        assert!(render(&s).is_err());
    }

    #[test]
    fn tarball_source_renders_fetchurl() {
        let mut s = hello();
        s.src = Source::Tarball {
            url: "https://example.com/a.tar.gz".into(),
            hash: "sha256-S9W/Quh7StBSLx7ofSaGPcOCOSoqHdm/bGnfEHAE/bk=".into(),
        };
        assert!(render(&s).unwrap().default_nix.contains("pkgs.fetchurl"));
    }

    #[test]
    fn escapes_nix_strings() {
        assert_eq!(nix_string(r#"a"b${c}\"#), r#""a\"b\${c}\\""#);
    }

    #[test]
    fn shell_quoting() {
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
        assert_eq!(shell_quote("$(x)`y`"), "'$(x)`y`'");
    }

    #[test]
    #[ignore]
    fn rendered_job_builds_with_nix() {
        let dir = std::env::temp_dir().join("bamix-render-test");
        render(&hello()).unwrap().write_to(&dir).unwrap();

        let out = std::process::Command::new("nix")
            .args(["build", "-f"])
            .arg(dir.join("default.nix"))
            .args(["--no-link", "--print-out-paths"])
            .output()
            .unwrap();

        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
        assert!(std::path::Path::new(&path).join("bin/hello").exists());
    }
}
