//! `bamix`: freezes a build spec for a public git repository, builds it with Nix on this
//! machine or on a paired worker, and can run a local result.

mod pair;
mod run;

use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{ExitCode, ExitStatus};
use std::time::Duration;

use analyzer::{FetchOptions, SpecOptions};
use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use common::{JobSpec, NixpkgsPin, printable};
use pairing::{Machines, Record, default_machines_file, default_source_cache};
use tokio::sync::mpsc;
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

const RESULT_LINK: &str = "result";

#[derive(Subcommand)]
enum Cmd {
    /// Analyze a repository and print the frozen job spec (YAML on stdout, summary on stderr).
    Analyze {
        /// https:// URL of a git repository, or a GitHub /tree/<ref> URL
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
    /// Build a repository URL or a job.yaml, here or on a paired worker, and link ./result.
    Build {
        /// https:// URL (also GitHub /tree/<ref>) or path to a job.yaml
        target: String,
        #[command(flatten)]
        spec: SpecArgs,
        #[command(flatten)]
        build: BuildArgs,
        /// Build on this paired worker (name or address) and fetch the result
        #[arg(long, conflicts_with_all = ["work_dir", "keep_workdir", "no_sandbox_check"])]
        machine: Option<String>,
        /// Print the outcome as JSON on stdout (progress and logs stay on stderr)
        #[arg(long)]
        json: bool,
    },
    /// Run or manage this machine as a worker.
    ///
    /// Without a subcommand, run the worker daemon.
    Worker {
        #[command(subcommand)]
        cmd: Option<pair::WorkerCmd>,
        #[command(flatten)]
        daemon: pair::DaemonArgs,
        /// Where the worker keeps its keys (default: ~/.local/state/bamix/worker)
        #[arg(long, global = true)]
        state_dir: Option<PathBuf>,
        #[arg(long, global = true, default_value = "nix")]
        nix_bin: PathBuf,
    },
    /// Pair with a running worker, using the code it printed.
    Pair(pair::PairArgs),
    /// Manage the workers this machine may use.
    Machine {
        #[command(subcommand)]
        cmd: pair::MachineCmd,
    },
    /// Write the Nix expression and phase scripts generated for a job.yaml, without building.
    Render {
        /// Path to a job.yaml
        spec: PathBuf,
        /// Directory to write default.nix, build.sh and install.sh into
        #[arg(long)]
        out: PathBuf,
    },
    /// Build, then run a program from the result.
    Run {
        /// https:// URL (also GitHub /tree/<ref>) or path to a job.yaml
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

/// Flags that shape the frozen spec. They only apply when the target is a repository URL.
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
    /// Names of the spec-shaping flags that were given.
    fn used_flags(&self) -> Vec<&'static str> {
        let given = [
            ("--ref", self.reference.is_some()),
            ("--name", self.name.is_some()),
            ("--native", !self.native.is_empty()),
            ("--lib", !self.libs.is_empty()),
            ("--env", !self.env.is_empty()),
            ("--configure", self.configure.is_some()),
            ("--build", self.build.is_some()),
            ("--check", self.check.is_some()),
            ("--install", self.install.is_some()),
            ("--accept-hints", self.accept_hints),
            ("--nixpkgs-rev", self.nixpkgs_rev.is_some()),
            ("--nixpkgs-sha256", self.nixpkgs_sha256.is_some()),
        ];
        given
            .into_iter()
            .filter_map(|(flag, used)| used.then_some(flag))
            .collect()
    }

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

fn use_colors() -> bool {
    std::io::stderr().is_terminal()
        && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
        && std::env::var_os("TERM").is_none_or(|v| v != "dumb")
}

fn print_log(line: &str) {
    eprintln!("{}", printable(line, use_colors()));
}

fn heading(title: &str) {
    print_log(&format!("\x1b[1m== {title} ==\x1b[0m"));
}

fn indent(text: &str) -> String {
    text.trim_end()
        .lines()
        .map(|l| format!("    {l}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn print_summary(spec: &JobSpec, fetched: Option<&analyzer::Fetched>) {
    heading("job spec");
    if let common::Source::Git { url, rev, hash } = &spec.src {
        eprintln!("source:    {url} @ {rev}");
        eprintln!("hash:      {hash}");
    }
    if let Some(Ok(a)) = fetched.map(|f| &f.analysis) {
        eprintln!("detected:  {}", a.provider);
    }
    if let Some(pin) = &spec.nixpkgs {
        eprintln!("nixpkgs:   {}", pin.rev);
    }
    if spec.project_nix.is_none() {
        eprintln!("tools:     {}", spec.native_build_inputs.join(" "));
        eprintln!("libs:      {}", spec.build_inputs.join(" "));
    }
    if spec.cargo_vendor {
        eprintln!("crates:    from Cargo.lock");
    }
    if !spec.python_wheels.is_empty() {
        eprintln!("wheels:    {} from uv.lock", spec.python_wheels.len());
    }
    if let Some(hash) = &spec.go_vendor_hash {
        eprintln!("modules:   {hash}");
    }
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

fn fetch_options(nix_bin: &Path) -> FetchOptions {
    FetchOptions {
        nix_bin: nix_bin.to_path_buf(),
        cache: default_source_cache().ok(),
        progress: print_step,
        ..FetchOptions::default()
    }
}

fn print_step(what: &str, took: Option<Duration>) {
    match took {
        None => eprint!("{what} ... "),
        Some(took) => eprintln!("{:.1}s", took.as_secs_f32()),
    }
}

/// A URL is analyzed and frozen into a spec; anything else must be a job.yaml.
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
        let used = args.used_flags();
        if !used.is_empty() {
            bail!(
                "{} only apply when the target is a repository URL; edit {target} instead",
                used.join(", ")
            );
        }
        let spec = JobSpec::from_path(Path::new(target))?;
        spec.validate()?;
        Ok(spec)
    }
}

async fn build(spec: &JobSpec, b: &BuildArgs, out_link: Option<&Path>) -> Result<BuildOutcome> {
    let mut opts = RunOptions {
        out_link: out_link.map(Path::to_path_buf),
        nix_bin: b.nix_bin.clone(),
        timeout: Duration::from_secs(b.timeout_secs),
        keep_workdir: b.keep_workdir,
        require_sandbox: !b.no_sandbox_check,
        ..RunOptions::default()
    };
    if let Some(d) = &b.work_dir {
        opts.work_root = d.clone();
    }
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let printer = tokio::spawn(async move {
        while let Some(line) = rx.recv().await {
            print_log(&line);
        }
    });
    heading("building");
    let outcome = run_job(spec, &opts, Some(tx)).await;
    let _ = printer.await;
    outcome
}

async fn build_on(record: &Record, spec: &JobSpec, b: &BuildArgs) -> Result<BuildOutcome> {
    heading(&format!("building on {}", record.name));
    let limit = Duration::from_secs(b.timeout_secs);
    remote::build(record, spec, limit, |progress| match progress {
        remote::Progress::Queued => eprintln!("waiting for another job to finish ..."),
        remote::Progress::Log(line) => print_log(&line),
    })
    .await
}

async fn fetch_result(record: &Record, out_path: &str, nix_bin: &Path) -> Result<()> {
    eprintln!();
    heading(&format!("fetching from {}", record.name));
    remote::fetch(record, out_path, nix_bin, Path::new(RESULT_LINK))
        .await
        .with_context(|| pair::trust_hint(record))?;
    print_result_link(out_path);
    Ok(())
}

fn print_result_link(out_path: &str) {
    eprintln!("result:  ./{RESULT_LINK} -> {out_path}");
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
        }
        BuildOutcome::Failed(f) => {
            let exit = f
                .exit_code
                .map_or_else(String::new, |code| format!(" (exit {code})"));
            let timed_out = if f.timed_out { ", timed out" } else { "" };
            eprintln!();
            print_log(&format!(
                "\x1b[31;1mBUILD FAILED\x1b[0m{exit}{timed_out} after {:.1}s",
                f.build_secs
            ));
            for l in f.log_tail.iter().chain(&f.error) {
                match l.strip_prefix("error:") {
                    Some(rest) => print_log(&format!("  \x1b[31;1merror:\x1b[0m{rest}")),
                    None => print_log(&format!("  {l}")),
                }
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

/// The exit code to report for a child: its own, or 128 plus the signal that killed it.
fn exit_status_code(status: ExitStatus) -> u8 {
    let code = status
        .code()
        .or_else(|| status.signal().map(|sig| 128 + sig))
        .unwrap_or(1);
    u8::try_from(code.clamp(0, 255)).unwrap_or(1)
}

async fn real_main() -> Result<ExitCode> {
    match Cli::parse().cmd {
        Cmd::Worker {
            cmd,
            daemon,
            state_dir,
            nix_bin,
        } => {
            match cmd {
                Some(cmd) => pair::worker(cmd, state_dir, &nix_bin)?,
                None => pair::daemon(daemon, state_dir, &nix_bin).await?,
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Pair(args) => {
            pair::pair(args).await?;
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Machine { cmd } => {
            pair::machine(cmd).await?;
            Ok(ExitCode::SUCCESS)
        }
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
        Cmd::Render { spec, out } => {
            let spec = JobSpec::from_path(&spec)?;
            common::render(&spec)?.write_to(&out)?;
            eprintln!("wrote {}", out.display());
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Build {
            target,
            spec,
            build: b,
            machine,
            json,
        } => {
            // Looked up first, so a mistyped name fails before the repository is analyzed.
            let record = machine
                .map(|m| Machines::new(default_machines_file()?).find(&m))
                .transpose()?;
            let frozen = load_spec(&target, &spec, &b.nix_bin)?;
            let outcome = match &record {
                Some(record) => build_on(record, &frozen, &b).await?,
                None => self::build(&frozen, &b, Some(Path::new(RESULT_LINK))).await?,
            };
            report(&outcome);
            if let BuildOutcome::Succeeded(ok) = &outcome {
                match &record {
                    Some(record) => fetch_result(record, &ok.out_path, &b.nix_bin).await?,
                    None => print_result_link(&ok.out_path),
                }
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&outcome)?);
            }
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
            let outcome = self::build(&frozen, &b, None).await?;
            report(&outcome);
            let BuildOutcome::Succeeded(ok) = outcome else {
                return Ok(ExitCode::from(1));
            };
            let program = run::find_binary(Path::new(&ok.out_path), bin.as_deref(), &frozen.name)?;
            eprintln!();
            heading(&format!("running {}", program.display()));
            let status = std::process::Command::new(&program).args(&args).status()?;
            Ok(ExitCode::from(exit_status_code(status)))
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
