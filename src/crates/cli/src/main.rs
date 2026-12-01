//! `bamix`: local mode (Phase 5 demo). Give it a public git URL, it freezes a build spec,
//! builds it with Nix on this machine, and can run the result. Talking to a dispatcher
//! comes in Phase 7.

mod run;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use analyzer::{FetchOptions, SpecOptions};
use anyhow::{Result, bail};
use clap::{Args, Parser, Subcommand};
use common::{JobSpec, NixpkgsPin};
use tokio::sync::mpsc;
use worker::cache::CacheConfig;
use worker::runner::{BuildOutcome, RunOptions, run_job};

#[derive(Parser)]
#[command(
    name = "bamix",
    version,
    about = "Build public git repositories reproducibly with Nix"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Analyze a repository and print the frozen job spec (YAML on stdout, summary on stderr).
    Analyze {
        /// https:// URL of a git repository
        url: String,
        #[command(flatten)]
        spec: SpecArgs,
        /// Write the YAML here instead of stdout
        #[arg(long)]
        out: Option<PathBuf>,
        /// nix binary used to hash the source
        #[arg(long, default_value = "nix")]
        nix_bin: PathBuf,
    },
    /// Build a repository URL or a job.yaml on this machine.
    Build {
        /// https:// URL or path to a job.yaml
        target: String,
        #[command(flatten)]
        spec: SpecArgs,
        #[command(flatten)]
        build: BuildArgs,
    },
    /// Build, then run a program from the result.
    Run {
        /// https:// URL or path to a job.yaml
        target: String,
        #[command(flatten)]
        spec: SpecArgs,
        #[command(flatten)]
        build: BuildArgs,
        /// Program in the result's bin/ directory (default: the only one, or the one named like the job)
        #[arg(long)]
        bin: Option<String>,
        /// Arguments for the program, after `--`
        #[arg(last = true)]
        args: Vec<String>,
    },
}

/// Flags that shape the frozen spec (ignored when the target is an existing job.yaml).
#[derive(Args, Clone, Default)]
struct SpecArgs {
    /// Branch, tag or full commit hash (default: the remote's HEAD)
    #[arg(long = "ref")]
    reference: Option<String>,
    /// Job name (default: the repository name)
    #[arg(long)]
    name: Option<String>,
    /// Add a build tool, e.g. --native cmake (repeatable)
    #[arg(long = "native", value_name = "ATTR")]
    native: Vec<String>,
    /// Add a library, e.g. --lib zlib (repeatable)
    #[arg(long = "lib", value_name = "ATTR")]
    libs: Vec<String>,
    /// Environment variable, e.g. --env CFLAGS=-O2 (repeatable)
    #[arg(long = "env", value_name = "KEY=VALUE")]
    env: Vec<String>,
    #[arg(long)]
    configure: Option<String>,
    #[arg(long)]
    build: Option<String>,
    #[arg(long)]
    check: Option<String>,
    #[arg(long)]
    install: Option<String>,
    /// Add every suggested dependency to the spec
    #[arg(long)]
    accept_hints: bool,
    #[arg(long, requires = "nixpkgs_sha256")]
    nixpkgs_rev: Option<String>,
    #[arg(long, requires = "nixpkgs_rev")]
    nixpkgs_sha256: Option<String>,
}

#[derive(Args, Clone)]
struct BuildArgs {
    #[arg(long, default_value = "nix")]
    nix_bin: PathBuf,
    #[arg(long)]
    work_dir: Option<PathBuf>,
    #[arg(long, default_value_t = 3600)]
    timeout_secs: u64,
    #[arg(long)]
    keep_workdir: bool,
    /// Skip the `sandbox = true` check (development only)
    #[arg(long)]
    no_sandbox_check: bool,
    /// Push the result here after building, e.g. ssh-ng://bamix-cache
    #[arg(long, requires = "signing_key")]
    cache_uri: Option<String>,
    #[arg(long, requires = "cache_uri")]
    signing_key: Option<PathBuf>,
}

fn parse_env(items: &[String]) -> Result<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    for item in items {
        let Some((k, v)) = item.split_once('=') else {
            bail!("--env expects KEY=VALUE, got {item:?}");
        };
        map.insert(k.to_string(), v.to_string());
    }
    Ok(map)
}

impl SpecArgs {
    fn to_options(&self) -> Result<SpecOptions> {
        Ok(SpecOptions {
            name: self.name.clone(),
            nixpkgs: self
                .nixpkgs_rev
                .clone()
                .zip(self.nixpkgs_sha256.clone())
                .map(|(rev, sha256)| NixpkgsPin { rev, sha256 }),
            extra_native: self.native.clone(),
            extra_libs: self.libs.clone(),
            env: parse_env(&self.env)?,
            configure: self.configure.clone(),
            build: self.build.clone(),
            check: self.check.clone(),
            install: self.install.clone(),
            accept_hints: self.accept_hints,
        })
    }
}

fn indent(text: &str) -> String {
    text.trim_end()
        .lines()
        .map(|l| format!("    {l}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn print_summary(spec: &JobSpec, fetched: Option<&analyzer::Fetched>) {
    eprintln!("== job spec ==");
    if let common::Source::Git { url, rev, hash } = &spec.src {
        eprintln!("source:    {url} @ {rev}");
        eprintln!("hash:      {hash}");
    }
    if let Some(Ok(a)) = fetched.map(|f| &f.analysis) {
        eprintln!("detected:  {}", a.provider);
    }
    eprintln!("nixpkgs:   {}", spec.nixpkgs.rev);
    eprintln!("tools:     {}", spec.native_build_inputs.join(" "));
    eprintln!("libs:      {}", spec.build_inputs.join(" "));
    for (label, text) in [
        ("configure", &spec.configure),
        ("build", &spec.build),
        ("check", &spec.check),
        ("install", &spec.install),
    ] {
        if !text.trim().is_empty() {
            eprintln!("{label}:\n{}", indent(text));
        }
    }
    if let Some(f) = fetched {
        for n in &f.notes {
            eprintln!("note: {n}");
        }
        if let Ok(a) = &f.analysis {
            for n in &a.notes {
                eprintln!("note: {n}");
            }
            for h in &a.hints {
                let have = spec.native_build_inputs.contains(&h.attr)
                    || spec.build_inputs.contains(&h.attr);
                if !have {
                    let flag = if h.native { "--native" } else { "--lib" };
                    eprintln!(
                        "suggestion: {flag} {} ({}; or --accept-hints)",
                        h.attr, h.reason
                    );
                }
            }
        }
    }
    eprintln!();
}

/// A URL is analyzed; anything else must be a job.yaml.
fn fetch_options(nix_bin: &Path) -> FetchOptions {
    FetchOptions {
        nix_bin: nix_bin.to_path_buf(),
        ..FetchOptions::default()
    }
}

fn load_spec(target: &str, args: &SpecArgs, nix_bin: &Path) -> Result<JobSpec> {
    if target.starts_with("https://") {
        eprintln!("analyzing {target} ...");
        let (spec, fetched) = analyzer::analyze_url(
            &fetch_options(nix_bin),
            target,
            args.reference.as_deref(),
            &args.to_options()?,
        )?;
        print_summary(&spec, Some(&fetched));
        Ok(spec)
    } else {
        let spec = JobSpec::from_path(std::path::Path::new(target))?;
        spec.validate()?;
        Ok(spec)
    }
}

async fn build(spec: &JobSpec, b: &BuildArgs) -> Result<BuildOutcome> {
    let mut opts =
        RunOptions {
            nix_bin: b.nix_bin.clone(),
            timeout: Duration::from_secs(b.timeout_secs),
            keep_workdir: b.keep_workdir,
            require_sandbox: !b.no_sandbox_check,
            cache: b.cache_uri.clone().zip(b.signing_key.clone()).map(
                |(store_uri, signing_key)| CacheConfig {
                    store_uri,
                    signing_key,
                },
            ),
            ..RunOptions::default()
        };
    if let Some(d) = &b.work_dir {
        opts.work_root = d.clone();
    }
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let printer = tokio::spawn(async move {
        while let Some(line) = rx.recv().await {
            eprintln!("| {line}");
        }
    });
    eprintln!("== building ==");
    let outcome = run_job(spec, &opts, Some(tx)).await;
    let _ = printer.await;
    outcome
}

fn report(outcome: &BuildOutcome) {
    match outcome {
        BuildOutcome::Succeeded(s) => {
            eprintln!("\nbuilt:   {}", s.out_path);
            eprintln!(
                "closure: {} paths, {} bytes",
                s.closure.len(),
                s.closure_nar_size
            );
            eprintln!("time:    {:.1}s", s.build_secs);
            if let Some(c) = &s.pushed_to {
                eprintln!("pushed:  {c}");
            }
        }
        BuildOutcome::Failed(f) => {
            eprintln!(
                "\nBUILD FAILED (exit {:?}{}) after {:.1}s",
                f.exit_code,
                if f.timed_out { ", timed out" } else { "" },
                f.build_secs
            );
            for l in f.log_tail.iter().chain(&f.error) {
                eprintln!("  {l}");
            }
            if f.error.iter().any(|l| l.contains("hash mismatch")) {
                eprintln!(
                    "\nhint: a hash mismatch usually means the source needs fetch options \
                           bamix doesn't support yet (submodules, LFS); the `got:` hash above is what Nix computed"
                );
            }
        }
    }
}

async fn real_main() -> Result<ExitCode> {
    match Cli::parse().cmd {
        Cmd::Analyze {
            url,
            spec,
            out,
            nix_bin,
        } => {
            let (frozen, fetched) = analyzer::analyze_url(
                &fetch_options(&nix_bin),
                &url,
                spec.reference.as_deref(),
                &spec.to_options()?,
            )?;
            print_summary(&frozen, Some(&fetched));
            let yaml = frozen.to_yaml()?;
            match out {
                Some(path) => {
                    std::fs::write(&path, yaml)?;
                    eprintln!("wrote {}", path.display());
                }
                None => print!("{yaml}"),
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Build {
            target,
            spec,
            build: b,
        } => {
            let frozen = load_spec(&target, &spec, &b.nix_bin)?;
            let outcome = self::build(&frozen, &b).await?;
            report(&outcome);
            Ok(match outcome {
                BuildOutcome::Succeeded(_) => ExitCode::SUCCESS,
                BuildOutcome::Failed(_) => ExitCode::from(1),
            })
        }
        Cmd::Run {
            target,
            spec,
            build: b,
            bin,
            args,
        } => {
            let frozen = load_spec(&target, &spec, &b.nix_bin)?;
            let outcome = self::build(&frozen, &b).await?;
            report(&outcome);
            let BuildOutcome::Succeeded(ok) = outcome else {
                return Ok(ExitCode::from(1));
            };
            let program = run::find_binary(
                std::path::Path::new(&ok.out_path),
                bin.as_deref(),
                &frozen.name,
            )?;
            eprintln!("\n== running {} ==", program.display());
            let status = std::process::Command::new(&program).args(&args).status()?;
            Ok(ExitCode::from(
                status.code().unwrap_or(1).clamp(0, 255) as u8
            ))
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    match real_main().await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(2)
        }
    }
}
