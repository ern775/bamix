//! Fetching and hashing a git source: resolve a ref to a commit, check it out, and compute
//! the hash `fetchgit` will expect (the NAR hash of the tree without `.git`).
//!
//! Git runs without the user's configuration. A global `core.autocrlf` or attributes file
//! would change the checked-out bytes, and with them the hash.

use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use common::is_git_rev;

#[derive(Debug, Clone)]
pub struct FetchOptions {
    /// Also allow local `file://` remotes. Only meant for tests.
    pub allow_local: bool,
    /// Limit for each git or nix command.
    pub timeout: Duration,
    /// nix binary used for `nix hash path`.
    pub nix_bin: PathBuf,
    /// Bare repository that keeps fetched commits, so that later fetches download only what is
    /// new. Must be an absolute path.
    pub cache: Option<PathBuf>,
    /// Called when a step of the analysis starts, and again with its duration when it ends.
    pub progress: fn(&str, Option<Duration>),
}

impl Default for FetchOptions {
    fn default() -> Self {
        Self {
            allow_local: false,
            timeout: Duration::from_secs(600),
            nix_bin: "nix".into(),
            cache: None,
            progress: |_, _| {},
        }
    }
}

impl FetchOptions {
    pub(crate) fn step<T>(&self, what: &str, work: impl FnOnce() -> T) -> T {
        (self.progress)(what, None);
        let started = Instant::now();
        let result = work();
        (self.progress)(what, Some(started.elapsed()));
        result
    }
}

/// Variables that would make git operate on some other repository.
const GIT_REDIRECT_VARS: [&str; 5] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
];

fn git(opts: &FetchOptions) -> Command {
    let mut c = Command::new("git");
    c.env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "true")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "protocol.allow=never",
            "-c",
            "protocol.https.allow=always",
            "-c",
            "core.attributesFile=/dev/null",
        ]);
    for var in GIT_REDIRECT_VARS {
        c.env_remove(var);
    }
    if opts.allow_local {
        c.args(["-c", "protocol.file.allow=always"]);
    }
    c
}

fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    })
}

#[derive(Debug)]
struct TimedOut(String);

impl std::fmt::Display for TimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TimedOut {}

/// Runs `cmd` in its own process group and returns its stdout. On timeout the whole group is
/// killed, because git starts helper processes (`git-remote-https`) that would otherwise
/// keep running.
pub(crate) fn run(cmd: &mut Command, what: &str, timeout: Duration) -> Result<String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to run {what} (is it installed?)"))?;
    let pgid = i32::try_from(child.id()).context("process id out of range")?;
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());

    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait().context("waiting for process failed")? {
            break status;
        }
        if Instant::now() >= deadline {
            // SAFETY: plain syscall on the group id `process_group(0)` gave the child.
            unsafe { libc::killpg(pgid, libc::SIGKILL) };
            let _ = child.wait();
            let secs = timeout.as_secs();
            return Err(TimedOut(format!("{what} timed out after {secs}s")).into());
        }
        std::thread::sleep(Duration::from_millis(20));
    };

    let stdout = stdout.join().unwrap_or_default();
    let stderr = stderr.join().unwrap_or_default();
    if !status.success() {
        bail!("{what} failed: {}", String::from_utf8_lossy(&stderr).trim());
    }
    Ok(String::from_utf8_lossy(&stdout).into_owned())
}

fn check_remote(url: &str) -> Result<()> {
    if url.starts_with('-') {
        bail!("refusing remote that looks like an option: {url:?}");
    }
    Ok(())
}

/// Resolves `reference` (branch, tag or full commit hash; default: the remote's HEAD).
pub fn resolve_rev(opts: &FetchOptions, url: &str, reference: Option<&str>) -> Result<String> {
    check_remote(url)?;
    if let Some(r) = reference {
        if is_git_rev(r) {
            return Ok(r.to_ascii_lowercase());
        }
        if r.starts_with('-') {
            bail!("invalid ref {r:?}");
        }
    }
    let patterns: Vec<String> = match reference {
        None => vec!["HEAD".into()],
        Some(r) => vec![
            format!("refs/heads/{r}"),
            format!("refs/tags/{r}"),
            format!("refs/tags/{r}^{{}}"),
        ],
    };
    let out = run(
        git(opts).arg("ls-remote").arg(url).args(&patterns),
        "git ls-remote",
        opts.timeout,
    )?;
    let find = |name: &str| {
        out.lines().find_map(|l| {
            let (sha, r) = l.split_once('\t')?;
            (r == name && is_git_rev(sha)).then(|| sha.to_string())
        })
    };
    let found = match reference {
        None => find("HEAD"),
        // the peeled ref comes first: for an annotated tag the plain ref names the tag object
        Some(r) => find(&format!("refs/tags/{r}^{{}}"))
            .or_else(|| find(&format!("refs/heads/{r}")))
            .or_else(|| find(&format!("refs/tags/{r}"))),
    };
    found.with_context(|| match reference {
        Some(r) => format!(
            "ref {r:?} not found in {url} (branches and tags only; pass a full commit hash for anything else)"
        ),
        None => format!("could not resolve HEAD of {url}"),
    })
}

fn fetch_cached(opts: &FetchOptions, url: &str, rev: &str, cache: &Path) -> Result<()> {
    let t = opts.timeout;
    std::fs::create_dir_all(cache).context("cannot create the source cache")?;
    run(
        git(opts).args(["init", "-q", "--bare"]).arg(cache),
        "git init",
        t,
    )?;
    let kept = format!("refs/bamix/{}", rev.to_ascii_lowercase());
    let git_dir = || {
        let mut c = git(opts);
        c.arg("--git-dir").arg(cache);
        c
    };
    let cached = run(
        git_dir().args(["rev-parse", "-q", "--verify", &format!("{kept}^{{commit}}")]),
        "git rev-parse",
        t,
    );
    if cached.is_ok() {
        return Ok(());
    }
    fetch_commit(opts, url, rev, cache)?;
    run(
        git_dir().args(["update-ref", &kept, rev]),
        "git update-ref",
        t,
    )?;
    Ok(())
}

fn fetch_commit(opts: &FetchOptions, url: &str, rev: &str, git_dir: &Path) -> Result<()> {
    let t = opts.timeout;
    let fetch = || {
        let mut c = git(opts);
        c.arg("--git-dir").arg(git_dir).args(["fetch", "-q"]);
        c
    };
    // Fetching a single commit by hash works on GitHub and most forges; otherwise fetch everything.
    let shallow = run(
        fetch().args(["--depth", "1"]).arg(url).arg(rev),
        "git fetch",
        t,
    );
    if let Err(e) = shallow {
        // a link too slow for one commit would only be slower with the whole history
        if e.is::<TimedOut>() {
            return Err(e);
        }
        run(
            fetch().arg(url).args([
                "+refs/heads/*:refs/remotes/origin/*",
                "+refs/tags/*:refs/tags/*",
            ]),
            "git fetch (full)",
            t,
        )?;
    }
    Ok(())
}

/// Checks out `rev` of `url` into `dest`, which must be empty or new.
pub fn fetch_checkout(opts: &FetchOptions, url: &str, rev: &str, dest: &Path) -> Result<()> {
    check_remote(url)?;
    if !is_git_rev(rev) {
        bail!("rev must be a full commit hash, got {rev:?}");
    }
    std::fs::create_dir_all(dest)?;
    let d = dest.to_string_lossy().into_owned();
    let t = opts.timeout;
    run(git(opts).args(["init", "-q", &d]), "git init", t)?;
    match &opts.cache {
        Some(cache) => {
            fetch_cached(opts, url, rev, cache)?;
            let mut objects = cache.join("objects").into_os_string().into_encoded_bytes();
            objects.push(b'\n');
            std::fs::write(dest.join(".git/objects/info/alternates"), objects)
                .context("cannot use the source cache")?;
        }
        None => fetch_commit(opts, url, rev, &dest.join(".git"))?,
    }
    run(
        git(opts).args(["-C", &d, "checkout", "-q", "--detach", rev]),
        "git checkout",
        t,
    )?;
    let head = run(
        git(opts).args(["-C", &d, "rev-parse", "HEAD"]),
        "git rev-parse",
        t,
    )?;
    if head.trim() != rev.to_ascii_lowercase() {
        bail!("checked out {} but expected {rev}", head.trim());
    }
    Ok(())
}

pub fn has_submodules(dir: &Path) -> bool {
    dir.join(".gitmodules").is_file()
}

/// Removes `.git`, then hashes the tree with `nix hash path`. That is the value `fetchgit`
/// verifies for a plain checkout (no submodules, no LFS).
pub fn hash_checkout(opts: &FetchOptions, dir: &Path) -> Result<String> {
    let dot_git = dir.join(".git");
    if dot_git.exists() {
        std::fs::remove_dir_all(&dot_git).context("removing .git before hashing")?;
    }
    let out = run(
        Command::new(&opts.nix_bin)
            .args([
                "--extra-experimental-features",
                "nix-command",
                "hash",
                "path",
                "--type",
                "sha256",
            ])
            .arg(dir),
        "nix hash path",
        opts.timeout,
    )?;
    normalize_to_sri(out.trim())
}

// Nix versions print hashes in different encodings, but fetchers want SRI.
const NIX32: &str = "0123456789abcdfghijklmnpqrsvwxyz";
const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64(bytes: &[u8]) -> String {
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |a, (i, b)| a | (u32::from(*b) << (16 - 8 * i)));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(B64[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn nix32_decode(s: &str) -> Result<Vec<u8>> {
    let len = s.len();
    let size = len * 5 / 8;
    let mut out = vec![0u8; size];
    for (idx, ch) in s.chars().enumerate() {
        let digit = NIX32
            .find(ch)
            .with_context(|| format!("invalid nix32 character {ch:?}"))? as u32;
        let n = len - idx - 1;
        let b = n * 5;
        let (i, j) = (b / 8, b % 8);
        out[i] |= (digit << j) as u8;
        let hi = (digit >> (8 - j)) as u8;
        if i + 1 < size {
            out[i + 1] |= hi;
        } else if hi != 0 {
            bail!("nix32 value out of range");
        }
    }
    Ok(out)
}

/// Accepts SRI (`sha256-…`), nix32 (52 chars) or hex (64 chars); returns SRI.
pub fn normalize_to_sri(s: &str) -> Result<String> {
    let s = s.trim();
    if let Some(b64) = s.strip_prefix("sha256-") {
        if b64.len() == 44 {
            return Ok(s.to_string());
        }
    } else if s.len() == 64 && s.chars().all(|c| c.is_ascii_hexdigit()) {
        let bytes: Vec<u8> = (0..32)
            .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16))
            .collect::<Result<_, _>>()?;
        return Ok(format!("sha256-{}", base64(&bytes)));
    } else if s.len() == 52 {
        return Ok(format!("sha256-{}", base64(&nix32_decode(s)?)));
    }
    bail!("unrecognised hash format from nix: {s:?}")
}

/// Splits `https://github.com/<owner>/<repo>/tree/<ref>` into the repository and the ref.
/// Everything after `tree/` is the ref, since branch names may contain `/`.
pub fn split_tree_url(url: &str) -> (&str, Option<&str>) {
    let split = || {
        let path = url.strip_prefix("https://github.com/")?;
        let mut parts = path.splitn(4, '/');
        let (owner, repo) = (parts.next()?, parts.next()?);
        if parts.next()? != "tree" {
            return None;
        }
        let reference = parts.next()?.trim_end_matches('/');
        let repo_end = url.len() - path.len() + owner.len() + 1 + repo.len();
        (!reference.is_empty()).then(|| (&url[..repo_end], Some(reference)))
    };
    split().unwrap_or((url, None))
}

/// `https://github.com/ern775/test-repo.git` -> `test-repo`, made safe for a job name.
pub fn repo_name(url: &str) -> String {
    // only the path says what the project is called, never the host
    let rest = url.strip_prefix("https://").unwrap_or(url);
    let path = rest.split_once('/').map_or("", |(_, p)| p);
    let last = path.rsplit('/').find(|seg| !seg.is_empty()).unwrap_or("");
    let last = last.strip_suffix(".git").unwrap_or(last);
    let cleaned: String = last
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let cleaned: String = cleaned
        .trim_start_matches(['-', '.'])
        .chars()
        .take(100)
        .collect();
    if cleaned.is_empty() {
        "project".into()
    } else {
        cleaned
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EMPTY_HEX: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    const EMPTY_NIX32: &str = "0mdqa9w1p6cmli6976v4wi0sw9r4p5prkj7lzfd1877wk11c9c73";
    const EMPTY_SRI: &str = "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=";

    #[test]
    fn hash_formats_normalize_to_sri() {
        assert_eq!(normalize_to_sri(EMPTY_HEX).unwrap(), EMPTY_SRI);
        assert_eq!(normalize_to_sri(EMPTY_NIX32).unwrap(), EMPTY_SRI);
        assert_eq!(normalize_to_sri(EMPTY_SRI).unwrap(), EMPTY_SRI);
        assert_eq!(
            normalize_to_sri(&format!("{EMPTY_NIX32}\n")).unwrap(),
            EMPTY_SRI
        );
        assert!(normalize_to_sri("sha256-short").is_err());
        assert!(normalize_to_sri("hello").is_err());
        assert!(
            normalize_to_sri(&"e".repeat(52)).is_err(),
            "'e' is not in the nix32 alphabet"
        );
    }

    #[test]
    fn names_from_urls() {
        assert_eq!(
            repo_name("https://github.com/ern775/test-repo"),
            "test-repo"
        );
        assert_eq!(repo_name("https://github.com/lz4/lz4.git"), "lz4");
        assert_eq!(repo_name("https://example.com/a/b/"), "b");
        assert_eq!(repo_name("https://example.com/we ird$name"), "we-ird-name");
        assert_eq!(repo_name("https://example.com/.hidden"), "hidden");
        assert_eq!(repo_name("https://"), "project");
        assert_eq!(repo_name("https://github.com"), "project");
    }

    #[test]
    fn tree_urls_split_into_repository_and_ref() {
        let repo = "https://github.com/Kopuz-org/kopuz";
        for (tail, reference) in [
            ("/tree/v1.5.0", "v1.5.0"),
            ("/tree/v1.5.0/", "v1.5.0"),
            ("/tree/feature/x", "feature/x"),
        ] {
            let url = format!("{repo}{tail}");
            assert_eq!(split_tree_url(&url), (repo, Some(reference)));
        }
        for url in [
            repo,
            "https://github.com/Kopuz-org/kopuz/tree/",
            "https://github.com/a/tree",
            "https://example.com/a/b/tree/main",
        ] {
            assert_eq!(split_tree_url(url), (url, None));
        }
    }

    fn sh(dir: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(dir)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?} failed");
    }

    /// A local origin with one commit on `main`, an annotated tag `v1` and a later commit.
    fn origin() -> (tempfile::TempDir, String, String) {
        let t = tempfile::tempdir().unwrap();
        let d = t.path();
        sh(d, &["init", "-q", "-b", "main", "."]);
        std::fs::write(d.join("Makefile"), "all:\n").unwrap();
        sh(d, &["add", "."]);
        sh(d, &["commit", "-q", "-m", "one"]);
        sh(d, &["tag", "-a", "v1", "-m", "v1"]);
        let first = String::from_utf8(
            Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(d)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();
        std::fs::write(d.join("second.txt"), "2").unwrap();
        sh(d, &["add", "."]);
        sh(d, &["commit", "-q", "-m", "two"]);
        let second = String::from_utf8(
            Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(d)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();
        (t, first, second)
    }

    #[test]
    fn commands_time_out_and_take_their_children_with_them() {
        let started = Instant::now();
        let err = run(
            Command::new("sh").args(["-c", "sleep 30 & wait"]),
            "sleeper",
            Duration::from_millis(300),
        )
        .unwrap_err();
        assert!(err.is::<TimedOut>(), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn failed_commands_report_their_stderr() {
        let err = run(
            Command::new("sh").args(["-c", "echo nope >&2; exit 3"]),
            "failing",
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert!(err.to_string().contains("failing failed: nope"), "{err}");
    }

    fn opts() -> FetchOptions {
        FetchOptions {
            allow_local: true,
            ..FetchOptions::default()
        }
    }

    #[test]
    fn resolves_head_branch_tag_and_sha() {
        let (t, first, second) = origin();
        let url = format!("file://{}", t.path().display());
        assert_eq!(resolve_rev(&opts(), &url, None).unwrap(), second);
        assert_eq!(resolve_rev(&opts(), &url, Some("main")).unwrap(), second);
        assert_eq!(
            resolve_rev(&opts(), &url, Some("v1")).unwrap(),
            first,
            "annotated tag must peel to its commit"
        );
        assert_eq!(
            resolve_rev(&opts(), &url, Some(&first.to_uppercase())).unwrap(),
            first
        );
        assert!(resolve_rev(&opts(), &url, Some("nope")).is_err());
        assert!(resolve_rev(&opts(), "-oops", None).is_err());
    }

    #[test]
    fn non_https_is_refused_by_default() {
        let (t, _, _) = origin();
        let url = format!("file://{}", t.path().display());
        assert!(resolve_rev(&FetchOptions::default(), &url, None).is_err());
    }

    #[test]
    fn checks_out_the_requested_commit() {
        let (t, first, second) = origin();
        let url = format!("file://{}", t.path().display());
        let dest = tempfile::tempdir().unwrap();
        fetch_checkout(&opts(), &url, &first, dest.path()).unwrap();
        assert!(dest.path().join("Makefile").exists());
        assert!(!dest.path().join("second.txt").exists());
        let dest2 = tempfile::tempdir().unwrap();
        fetch_checkout(&opts(), &url, &second, dest2.path()).unwrap();
        assert!(dest2.path().join("second.txt").exists());
        assert!(fetch_checkout(&opts(), &url, "abc", dest2.path()).is_err());
    }

    #[test]
    fn cached_commits_are_not_fetched_again() {
        let (t, first, second) = origin();
        let url = format!("file://{}", t.path().display());
        let cache = tempfile::tempdir().unwrap();
        let opts = FetchOptions {
            cache: Some(cache.path().into()),
            ..opts()
        };
        let dest = tempfile::tempdir().unwrap();
        fetch_checkout(&opts, &url, &first, dest.path()).unwrap();
        drop(t);

        let again = tempfile::tempdir().unwrap();
        fetch_checkout(&opts, &url, &first, again.path()).unwrap();
        assert!(again.path().join("Makefile").exists());
        assert!(!again.path().join("second.txt").exists());
        let other = tempfile::tempdir().unwrap();
        assert!(fetch_checkout(&opts, &url, &second, other.path()).is_err());
    }

    fn have_nix() -> bool {
        Command::new("nix")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    #[test]
    fn hash_ignores_dot_git_and_changes_with_content() {
        if !have_nix() {
            eprintln!("skipped: nix not installed");
            return;
        }
        let (t, first, second) = origin();
        let url = format!("file://{}", t.path().display());
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        fetch_checkout(&opts(), &url, &first, a.path()).unwrap();
        fetch_checkout(&opts(), &url, &second, b.path()).unwrap();
        let ha = hash_checkout(&opts(), a.path()).unwrap();
        let hb = hash_checkout(&opts(), b.path()).unwrap();
        assert!(ha.starts_with("sha256-") && ha.len() == 51);
        assert_ne!(ha, hb);
        assert!(!a.path().join(".git").exists());
        // same content again (different directory) gives the same hash
        let c = tempfile::tempdir().unwrap();
        fetch_checkout(&opts(), &url, &first, c.path()).unwrap();
        assert_eq!(hash_checkout(&opts(), c.path()).unwrap(), ha);
    }
}
