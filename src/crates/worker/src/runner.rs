//! Runs one job through `nix build` on this machine and reports how it went.
//!
//! `run_job` returns `Err` when something other than the job went wrong: nix is missing,
//! the sandbox is off or output cannot be parsed. It returns
//! `Ok(BuildOutcome::Failed)` when `nix build` exited non-zero or timed out. Nix uses the
//! same exit status for a failing builder and for fetch or evaluation errors, so those end
//! up as `Failed` too.

use std::collections::VecDeque;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
pub use common::{BuildFailure, BuildOutcome, BuildSuccess};
use common::{JobSpec, printable, render};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc::UnboundedSender;

use crate::nixjson;
use crate::nixlog::NixLog;

/// Receives build log lines as they are printed.
pub type LogTx = UnboundedSender<String>;

/// Longest chunk read at once from a child's stderr. A longer line is split, which keeps
/// memory bounded for tools that print progress bars without newlines.
const MAX_LINE_BYTES: u64 = 64 * 1024;

/// Timeout for the short nix queries (config, path-info, log, sign).
const QUERY_TIMEOUT: Duration = Duration::from_secs(120);

const LOG_FORMAT: [&str; 2] = ["--log-format", "internal-json"];

/// A binary cache `nix build` may fetch from, and the key its paths are signed with.
#[derive(Debug, Clone)]
pub struct Substituter {
    pub url: String,
    pub public_key: String,
}

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub nix_bin: PathBuf,
    pub work_root: PathBuf,
    /// Limit for `nix build` itself.
    pub timeout: Duration,
    pub keep_workdir: bool,
    /// Register each result as a GC root named after the job id. See `roots::GcRoots`.
    pub root_dir: Option<PathBuf>,
    /// Link the result here. Ignored if `root_dir` is set.
    pub out_link: Option<PathBuf>,
    pub require_sandbox: bool,
    pub log_tail_lines: usize,
    /// Nix ignores these unless the user running it is in `trusted-users`.
    pub substituters: Vec<Substituter>,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            nix_bin: "nix".into(),
            work_root: default_work_root(),
            timeout: Duration::from_secs(3600),
            keep_workdir: false,
            root_dir: None,
            out_link: None,
            require_sandbox: true,
            log_tail_lines: 200,
            substituters: Vec::new(),
        }
    }
}

/// A directory per user, so two users on one machine do not share (or fight over) it.
fn default_work_root() -> PathBuf {
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    std::env::temp_dir().join(format!("bamix-worker-{uid}"))
}

/// Per-job work directory, removed on drop unless `keep` is set.
struct WorkDir {
    path: PathBuf,
    keep: bool,
}

impl WorkDir {
    fn create(path: PathBuf, keep: bool) -> Result<Self> {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&path)
            .with_context(|| format!("cannot create work dir {}", path.display()))?;
        Ok(Self { path, keep })
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

fn new_job_id(name: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{name}-{nanos:x}-{}", std::process::id())
}

/// The id becomes a directory name, so it must not be able to leave the work root.
fn check_job_id(id: &str) -> Result<()> {
    let ok = !id.is_empty()
        && id.len() <= 160
        && !id.starts_with('.')
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'));
    if !ok {
        bail!("invalid job id: {id:?}");
    }
    Ok(())
}

/// Kills a child's whole process group when dropped, so cancelling a run leaves nothing
/// behind. Call `disarm` once the child has exited: the group id may be reused afterwards.
struct GroupGuard(Option<i32>);

impl GroupGuard {
    fn kill(&mut self) {
        if let Some(pgid) = self.0.take() {
            // SAFETY: killpg only takes a group id, and this one was created for our child
            // by `process_group(0)`.
            unsafe { libc::killpg(pgid, libc::SIGKILL) };
        }
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for GroupGuard {
    fn drop(&mut self) {
        self.kill();
    }
}

struct Captured {
    status: Option<ExitStatus>,
    stdout: String,
    tail: Vec<String>,
    timed_out: bool,
}

/// Runs `cmd` in its own process group, forwarding stderr line by line and keeping the last
/// `tail_lines` of it. The whole group is killed on timeout or if the future is dropped.
async fn run_streaming(
    mut cmd: Command,
    mut format: Option<NixLog>,
    timeout: Duration,
    log: Option<&LogTx>,
    tail_lines: usize,
) -> Result<Captured> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = cmd.spawn().context("failed to spawn process")?;
    let mut guard = GroupGuard(child.id().and_then(|pid| i32::try_from(pid).ok()));

    let mut stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");

    let out_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf).await;
        String::from_utf8_lossy(&buf).into_owned()
    });

    let log = log.cloned();
    let err_task = tokio::spawn(async move {
        let mut reader = BufReader::new(stderr);
        let mut raw = Vec::new();
        let mut tail: VecDeque<String> = VecDeque::new();
        loop {
            raw.clear();
            // Read bytes, not str: a single invalid UTF-8 byte must not end the loop,
            // because the child would then be killed by SIGPIPE on its next write.
            let read = (&mut reader)
                .take(MAX_LINE_BYTES)
                .read_until(b'\n', &mut raw)
                .await;
            match read {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let line = String::from_utf8_lossy(&raw)
                .trim_end_matches(['\n', '\r'])
                .to_string();
            let lines = match &mut format {
                Some(format) => format.lines(&line),
                None => vec![line],
            };
            for line in lines {
                if let Some(tx) = &log {
                    let _ = tx.send(line.clone());
                }
                if tail_lines > 0 {
                    if tail.len() == tail_lines {
                        tail.pop_front();
                    }
                    tail.push_back(printable(&line, false));
                }
            }
        }
        tail.into_iter().collect::<Vec<_>>()
    });

    let (status, timed_out) = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(status) => {
            guard.disarm();
            (Some(status.context("waiting for process failed")?), false)
        }
        Err(_) => {
            guard.kill();
            let _ = child.wait().await;
            (None, true)
        }
    };

    Ok(Captured {
        status,
        stdout: out_task.await.unwrap_or_default(),
        tail: err_task.await.unwrap_or_default(),
        timed_out,
    })
}

/// Runs a nix command started with `LOG_FORMAT`, whose output is part of the build log.
async fn run_logged(cmd: Command, opts: &RunOptions, log: Option<&LogTx>) -> Result<Captured> {
    let format = Some(NixLog::default());
    run_streaming(cmd, format, opts.timeout, log, opts.log_tail_lines).await
}

pub(crate) fn nix_cmd(opts: &RunOptions, args: &[&str]) -> Command {
    let mut c = Command::new(&opts.nix_bin);
    c.args(["--extra-experimental-features", "nix-command"])
        .args(args);
    c
}

/// Runs a short nix command and returns its stdout.
pub(crate) async fn nix_output(opts: &RunOptions, args: &[&str]) -> Result<String> {
    let cap = run_streaming(nix_cmd(opts, args), None, QUERY_TIMEOUT, None, 20).await?;
    if cap.timed_out {
        bail!(
            "`nix {}` timed out after {}s",
            args.join(" "),
            QUERY_TIMEOUT.as_secs()
        );
    }
    match cap.status {
        Some(s) if s.success() => Ok(cap.stdout),
        _ => bail!("`nix {}` failed: {}", args.join(" "), cap.tail.join(" | ")),
    }
}

/// Refuses to build unless nix reports `sandbox = true`.
pub async fn preflight_sandbox(opts: &RunOptions) -> Result<()> {
    let cfg = match nix_output(opts, &["config", "show"]).await {
        Ok(s) => s,
        Err(first) => nix_output(opts, &["show-config"]).await.map_err(|second| {
            anyhow!(
                "could not read nix config: `nix config show` failed ({first:#}); \
                 `nix show-config` failed ({second:#})"
            )
        })?,
    };
    match nixjson::parse_sandbox_setting(&cfg).as_deref() {
        Some("true") => Ok(()),
        Some(other) => bail!("nix `sandbox` is {other:?}; refusing to run untrusted builds"),
        None => bail!("could not find `sandbox` in nix config output"),
    }
}

pub async fn run_job(
    spec: &JobSpec,
    opts: &RunOptions,
    log: Option<LogTx>,
) -> Result<BuildOutcome> {
    run_job_as(new_job_id(&spec.name), spec, opts, log).await
}

/// Like `run_job`, with a caller-chosen job id.
pub async fn run_job_as(
    job_id: String,
    spec: &JobSpec,
    opts: &RunOptions,
    log: Option<LogTx>,
) -> Result<BuildOutcome> {
    check_job_id(&job_id)?;
    let rendered = render(spec)?;
    if opts.require_sandbox {
        preflight_sandbox(opts).await?;
    }

    let work = WorkDir::create(opts.work_root.join(&job_id), opts.keep_workdir)?;
    rendered.write_to(&work.path)?;

    let started = Instant::now();
    let nixpkgs = match rendered.nixpkgs_expr() {
        Some(expr) => {
            let mut eval = nix_cmd(opts, &["eval", "--raw", "--expr", expr]);
            eval.args(LOG_FORMAT);
            let cap = run_logged(eval, opts, log.as_ref()).await?;
            if cap.timed_out || !cap.status.is_some_and(|s| s.success()) {
                let build_secs = started.elapsed().as_secs_f64();
                return Ok(BuildOutcome::Failed(
                    failure_report(opts, job_id, &cap, build_secs).await,
                ));
            }
            Some(cap.stdout)
        }
        None => None,
    };
    let mut build = nix_cmd(opts, &["build", "--json"]);
    build
        .args(LOG_FORMAT)
        .args(rendered.build_args(&work.path, nixpkgs.as_deref()))
        // its entries would be readable by a restricted evaluation
        .env_remove("NIX_PATH");
    let root = opts.root_dir.as_ref().map(|dir| dir.join(&job_id));
    match root.as_ref().or(opts.out_link.as_ref()) {
        Some(link) => build.arg("--out-link").arg(link),
        None => build.arg("--no-link"),
    };
    add_substituters(&mut build, &opts.substituters);
    let cap = run_logged(build, opts, log.as_ref()).await?;
    let build_secs = started.elapsed().as_secs_f64();

    if cap.timed_out || !cap.status.is_some_and(|s| s.success()) {
        return Ok(BuildOutcome::Failed(
            failure_report(opts, job_id, &cap, build_secs).await,
        ));
    }

    let (out_path, drv_path) = nixjson::parse_build_json(&cap.stdout)?;
    let closure = closure_of(opts, &out_path).await?;
    let closure_nar_size = closure.iter().filter_map(|e| e.nar_size).sum();

    Ok(BuildOutcome::Succeeded(BuildSuccess {
        job_id,
        out_path,
        drv_path,
        closure,
        closure_nar_size,
        build_secs,
    }))
}

fn add_substituters(build: &mut Command, substituters: &[Substituter]) {
    if substituters.is_empty() {
        return;
    }
    let join = |part: fn(&Substituter) -> &str| {
        substituters.iter().map(part).collect::<Vec<_>>().join(" ")
    };
    build
        .args(["--option", "extra-substituters", &join(|s| &s.url)])
        .args([
            "--option",
            "extra-trusted-public-keys",
            &join(|s| &s.public_key),
        ])
        // Build it here if a substituter fails halfway.
        .args(["--option", "fallback", "true"]);
}

/// Builds the failure report. The build log comes from `nix log` when it has content;
/// nix's own error block (hash mismatches, missing attributes, ...) is kept separately
/// because `nix log` does not include it.
async fn failure_report(
    opts: &RunOptions,
    job_id: String,
    cap: &Captured,
    build_secs: f64,
) -> BuildFailure {
    let (log_part, error_part) = nixjson::split_error_block(&cap.tail);
    let mut log_tail = log_part.to_vec();
    let drv_path = nixjson::find_drv_path(&cap.tail);
    if let Some(drv) = &drv_path
        && let Ok(full) = nix_output(opts, &["log", drv]).await
    {
        let lines = nixjson::strip_nix_markers(&full);
        if !lines.is_empty() {
            let skip = lines.len().saturating_sub(opts.log_tail_lines);
            log_tail = lines[skip..].to_vec();
        }
    }
    BuildFailure {
        job_id,
        exit_code: cap.status.and_then(|s| s.code()),
        timed_out: cap.timed_out,
        drv_path,
        log_tail,
        error: error_part.to_vec(),
        build_secs,
    }
}

/// `nix path-info --json` of `path`, with extra flags such as `-r`.
pub(crate) async fn path_info(opts: &RunOptions, flags: &[&str], path: &str) -> Result<String> {
    // Newer nix warns, and will eventually refuse, `--json` without an explicit format;
    // older nix does not know `--json-format`.
    let mut args = vec!["path-info", "--json"];
    args.extend_from_slice(flags);
    let versioned = [&args[..], &["--json-format", "1", path]].concat();
    match nix_output(opts, &versioned).await {
        Ok(json) => Ok(json),
        Err(_) => nix_output(opts, &[&args[..], &[path]].concat()).await,
    }
}

/// Runtime closure of `out_path`, with sizes.
async fn closure_of(opts: &RunOptions, out_path: &str) -> Result<Vec<common::ClosureEntry>> {
    let json = path_info(opts, &["-r"], out_path).await?;
    let closure = nixjson::parse_path_info(&json)?;
    if !closure.iter().any(|e| e.path == out_path) {
        bail!("closure does not contain the build output {out_path}");
    }
    Ok(closure)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_ids_cannot_escape_the_work_root() {
        for bad in ["", "..", "../evil", "a/b", ".hidden", "a b", "a\nb"] {
            assert!(check_job_id(bad).is_err(), "accepted {bad:?}");
        }
        for ok in ["hello-c-18e9-1234", "a.b_c-d", "lz4"] {
            check_job_id(ok).unwrap();
        }
    }

    #[test]
    fn default_work_root_is_per_user() {
        let root = default_work_root();
        let name = root.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("bamix-worker-") && name[13..].parse::<u32>().is_ok());
    }
}
