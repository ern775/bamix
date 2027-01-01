//! Turns a repository URL into a frozen `JobSpec`.
//!
//! This runs when a job is created. The spec it produces is plain data that can be read,
//! edited and committed, and nothing here influences the build once the spec exists.

mod cargo;
mod files;
mod go;
mod hints;
mod node;
mod npm;
mod plan;
mod providers;
mod python;
pub mod source;
mod uv;

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail};
use common::{
    JobSpec, NixpkgsPin, NodePackage, ProjectNix, SCHEMA_VERSION, Source, Wheel, check_https_url,
};

pub use files::RepoFiles;
pub use plan::{Analysis, BuildPlan, DepHint};
pub use providers::{Provider, all as all_providers};
pub use source::FetchOptions;

/// nixpkgs pin used unless the caller supplies one. Known to build with the public cache.
pub const DEFAULT_NIXPKGS_REV: &str = "f4a03c008967841f2a0b3cb7c436fc6fc31671f6";
pub const DEFAULT_NIXPKGS_SHA256: &str = "0x9zk8y0n31hll1alqppw83lz6n0azf4ssja214lw962zgc6f9nf";

pub fn default_nixpkgs() -> NixpkgsPin {
    NixpkgsPin {
        rev: DEFAULT_NIXPKGS_REV.into(),
        sha256: DEFAULT_NIXPKGS_SHA256.into(),
    }
}

/// Decide how to build the checkout at `root`.
///
/// 1. A `bamix.yaml` in the repo wins outright.
/// 2. Otherwise the repo's `flake.nix`, or else its `default.nix`, is built as it is.
/// 3. Otherwise the first matching provider (see `providers::all` for the order); other
///    matches are listed in the notes so ambiguity is visible.
pub fn analyze_dir(root: &Path) -> Result<Analysis> {
    let f = RepoFiles::new(root);

    if let Some(text) = f.read_override("bamix.yaml")? {
        let plan: BuildPlan =
            serde_saphyr::from_str(&text).context("repo's bamix.yaml is invalid")?;
        plan.ensure_useful("bamix.yaml")?;
        return Ok(Analysis {
            provider: "bamix.yaml".into(),
            plan,
            notes: vec!["using the repository's own bamix.yaml; detection skipped".into()],
            hints: vec![],
        });
    }

    for (file, kind) in [
        ("flake.nix", ProjectNix::Flake),
        ("default.nix", ProjectNix::Default),
    ] {
        if f.has(file) {
            return Ok(Analysis {
                provider: file.into(),
                plan: BuildPlan {
                    project_nix: Some(kind),
                    ..BuildPlan::default()
                },
                notes: vec![format!(
                    "building the project's own {file}; pass --build and --install to replace it"
                )],
                hints: vec![],
            });
        }
    }

    let providers = providers::all();
    let matching: Vec<&Box<dyn Provider>> = providers.iter().filter(|p| p.detect(&f)).collect();
    let Some(first) = matching.first() else {
        let names: Vec<&str> = providers.iter().map(|p| p.name()).collect();
        bail!(
            "no supported build system found (looked for: {}). Commit a `bamix.yaml` with \
             build/install steps, or pass --build and --install",
            names.join(", ")
        );
    };

    let planned = first.plan(&f)?;
    let mut notes = planned.notes;
    if matching.len() > 1 {
        let others: Vec<&str> = matching[1..].iter().map(|p| p.name()).collect();
        notes.push(format!(
            "also found markers for: {}; used {} (highest priority)",
            others.join(", "),
            first.name()
        ));
    }
    let texts: Vec<String> = planned
        .hint_files
        .iter()
        .filter_map(|n| f.read(n))
        .collect();
    let mut hints = hints::scan(&texts);
    // anything the plan already includes is not a suggestion
    hints.retain(|h| {
        !planned.plan.native_build_inputs.contains(&h.attr)
            && !planned.plan.build_inputs.contains(&h.attr)
    });

    Ok(Analysis {
        provider: first.name().into(),
        plan: planned.plan,
        notes,
        hints,
    })
}

/// Result of fetching and looking at a repository.
#[derive(Debug)]
pub struct Fetched {
    pub url: String,
    pub rev: String,
    /// SRI hash that `fetchgit` will verify.
    pub hash: String,
    /// `Err` holds the reason detection failed; manual overrides can still rescue it.
    pub analysis: std::result::Result<Analysis, String>,
    pub cargo_git_hashes: BTreeMap<String, String>,
    pub python_wheels: Vec<Wheel>,
    pub node_packages: Vec<NodePackage>,
    pub node_dev_packages: Vec<NodePackage>,
    pub notes: Vec<String>,
}

/// Resolve `reference`, check the commit out into a temp dir, analyze and hash it.
pub fn fetch_and_analyze(
    opts: &FetchOptions,
    url: &str,
    reference: Option<&str>,
) -> Result<Fetched> {
    let rev = source::resolve_rev(opts, url, reference)?;
    let tmp = tempfile::tempdir().context("cannot create temp dir")?;
    source::fetch_checkout(opts, url, &rev, tmp.path())?;

    let mut notes = Vec::new();
    if source::has_submodules(tmp.path()) {
        notes.push(
            "repository uses git submodules; they are NOT fetched, so the build may fail".into(),
        );
    }
    let mut cargo_git_hashes = BTreeMap::new();
    let mut python_wheels = Vec::new();
    let mut node_packages = Vec::new();
    let mut node_dev_packages = Vec::new();
    let analysis = analyze_dir(tmp.path())
        .and_then(|a| {
            if a.plan.cargo_vendor {
                let lock = RepoFiles::new(tmp.path())
                    .read_override("Cargo.lock")?
                    .context("cargo_vendor needs a Cargo.lock in the repository")?;
                cargo_git_hashes = cargo::git_hashes(opts, &lock)?;
            }
            if a.plan.python_vendor {
                let lock = RepoFiles::new(tmp.path())
                    .read_lock("uv.lock")?
                    .context("python_vendor needs a uv.lock in the repository")?;
                let locked = uv::wheels(&lock)?;
                if !locked.skipped.is_empty() {
                    notes.push(format!(
                        "no Linux wheel for: {}; the build fails if one of them is needed",
                        locked.skipped.join(", ")
                    ));
                }
                python_wheels = locked.wheels;
            }
            if a.plan.node_vendor {
                let files = RepoFiles::new(tmp.path());
                let package = files
                    .read_override("package.json")?
                    .context("node_vendor needs a package.json in the repository")?;
                let lock = files
                    .read_lock("package-lock.json")?
                    .context("node_vendor needs a package-lock.json in the repository")?;
                let needs = node::requirements(&package)?;
                let locked = npm::packages(&lock, &needs.dependencies, &needs.dev_dependencies)?;
                if !locked.skipped.is_empty() {
                    notes.push(format!(
                        "left out optional packages for specific platforms: {}",
                        locked.skipped.join(", ")
                    ));
                }
                if !locked.install_scripts.is_empty() {
                    notes.push(format!(
                        "install scripts do not run for: {}",
                        locked.install_scripts.join(", ")
                    ));
                }
                node_packages = locked.packages;
                node_dev_packages = locked.dev_packages;
            }
            Ok(a)
        })
        .map_err(|e| format!("{e:#}"));
    let hash = source::hash_checkout(opts, tmp.path())?;
    Ok(Fetched {
        url: url.into(),
        rev,
        hash,
        analysis,
        cargo_git_hashes,
        python_wheels,
        node_packages,
        node_dev_packages,
        notes,
    })
}

#[derive(Debug, Clone, Default)]
pub struct SpecOptions {
    pub name: Option<String>,
    pub nixpkgs: Option<NixpkgsPin>,
    pub extra_native: Vec<String>,
    pub extra_libs: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub configure: Option<String>,
    pub build: Option<String>,
    pub check: Option<String>,
    pub install: Option<String>,
    /// Add every dependency hint to the spec.
    pub accept_hints: bool,
}

fn push_unique(list: &mut Vec<String>, item: &str) {
    if !list.iter().any(|x| x == item) {
        list.push(item.to_string());
    }
}

/// Freeze a `Fetched` result plus the user's overrides into a validated `JobSpec`.
pub fn build_spec(fetched: &Fetched, opts: &SpecOptions) -> Result<JobSpec> {
    let manual = opts.build.is_some() && opts.install.is_some();
    let (mut plan, hints) = match &fetched.analysis {
        Ok(a) => (a.plan.clone(), a.hints.clone()),
        Err(_) if manual => (BuildPlan::default(), vec![]),
        Err(why) => bail!("{why}"),
    };
    // both steps given: the user wants their own build, not the project's Nix file
    if manual && plan.project_nix.is_some() {
        plan = BuildPlan::default();
    }

    // compiled wheels expect libraries where other distributions have them
    if fetched
        .python_wheels
        .iter()
        .any(|w| w.target().is_some_and(|t| t.arch.is_some()))
    {
        push_unique(&mut plan.native_build_inputs, "autoPatchelfHook");
        for lib in ["stdenv.cc.cc.lib", "zlib"] {
            push_unique(&mut plan.build_inputs, lib);
        }
    }

    if opts.accept_hints {
        for h in &hints {
            let list = if h.native {
                &mut plan.native_build_inputs
            } else {
                &mut plan.build_inputs
            };
            push_unique(list, &h.attr);
        }
    }
    for n in &opts.extra_native {
        push_unique(&mut plan.native_build_inputs, n);
    }
    for l in &opts.extra_libs {
        push_unique(&mut plan.build_inputs, l);
    }
    plan.env.extend(opts.env.clone());
    if let Some(s) = &opts.configure {
        plan.configure = s.clone();
    }
    if let Some(s) = &opts.build {
        plan.build = s.clone();
    }
    if let Some(s) = &opts.check {
        plan.check = s.clone();
    }
    if let Some(s) = &opts.install {
        plan.install = s.clone();
    }

    let spec = JobSpec {
        schema_version: SCHEMA_VERSION,
        name: opts
            .name
            .clone()
            .unwrap_or_else(|| source::repo_name(&fetched.url)),
        nixpkgs: match plan.project_nix {
            Some(ProjectNix::Flake) => opts.nixpkgs.clone(),
            _ => Some(opts.nixpkgs.clone().unwrap_or_else(default_nixpkgs)),
        },
        src: Source::Git {
            url: fetched.url.clone(),
            rev: fetched.rev.clone(),
            hash: fetched.hash.clone(),
        },
        project_nix: plan.project_nix,
        native_build_inputs: plan.native_build_inputs,
        build_inputs: plan.build_inputs,
        cargo_vendor: plan.cargo_vendor,
        cargo_git_hashes: fetched.cargo_git_hashes.clone(),
        go_vendor_hash: plan.go_vendor.then(|| go::UNKNOWN_HASH.into()),
        python_wheels: fetched.python_wheels.clone(),
        node_packages: fetched.node_packages.clone(),
        node_dev_packages: fetched.node_dev_packages.clone(),
        env: plan.env,
        configure: plan.configure,
        build: plan.build,
        check: plan.check,
        install: plan.install,
    };
    spec.validate()?;
    Ok(spec)
}

/// The whole pipeline for a public https repository, given by its URL or a GitHub tree URL.
pub fn analyze_url(
    fetch: &FetchOptions,
    url: &str,
    reference: Option<&str>,
    opts: &SpecOptions,
) -> Result<(JobSpec, Fetched)> {
    check_https_url(url)?;
    let (url, tree_ref) = source::split_tree_url(url);
    if reference.is_some() && tree_ref.is_some() {
        bail!("the url already names a ref; drop --ref");
    }
    let reference = reference.or(tree_ref);
    let fetched = fetch_and_analyze(fetch, url, reference)?;
    let mut spec = build_spec(&fetched, opts)?;
    if spec.go_vendor_hash.is_some() {
        spec.go_vendor_hash = Some(go::vendor_hash(fetch, &spec)?);
    }
    Ok((spec, fetched))
}

#[cfg(test)]
mod tests;
