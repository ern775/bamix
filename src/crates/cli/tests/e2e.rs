//! Runs the real `bamix` binary against a fake `nix`, so the whole local flow
//! (load spec, build, find the program, exec it with stdio passed through) is covered
//! without needing Nix or the network.

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

const JOB: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../examples/hello-c/job.yaml"
);

/// Executing a script right after writing it can fail with ETXTBSY ("Text file busy") when
/// another test thread forks while the file is still open for writing. Run it once,
/// retrying, so every later real invocation is safe.
fn wait_until_executable(path: &Path) {
    for _ in 0..300 {
        match std::process::Command::new(path)
            .arg("--bamix-warmup")
            .output()
        {
            Err(e) if e.raw_os_error() == Some(26) => {
                std::thread::sleep(std::time::Duration::from_millis(10))
            }
            _ => return,
        }
    }
    panic!("{} stayed busy", path.display());
}

const PROGRAM: &str = "#!/bin/sh\necho \"built program, args: $*\"\ncat\n";

fn fake_nix(dir: &Path, build_exit: i32) -> std::path::PathBuf {
    fake_nix_with_program(dir, build_exit, PROGRAM)
}

fn fake_nix_with_program(dir: &Path, build_exit: i32, program: &str) -> std::path::PathBuf {
    let out = dir.join("out");
    std::fs::create_dir_all(out.join("bin")).unwrap();
    let prog = out.join("bin/hello");
    std::fs::write(&prog, program).unwrap();
    std::fs::set_permissions(&prog, std::fs::Permissions::from_mode(0o755)).unwrap();

    let out = out.display();
    let args = dir.join("build.args");
    let args = args.display();
    let script = format!(
        r#"#!/bin/sh
case "$*" in
  *"config show"*) echo "sandbox = true" ;;
  *" path-info "*) echo '{{"{out}":{{"narSize":10,"references":[]}}}}' ;;
  *" build "*)
    echo "$*" > "{args}"
    echo "fake building" >&2
    [ {build_exit} -ne 0 ] && {{ echo "error: Cannot build '/nix/store/x-hello-c.drv'." >&2; exit {build_exit}; }}
    echo '[{{"drvPath":"/nix/store/x-hello-c.drv","outputs":{{"out":"{out}"}}}}]' ;;
  *" log "*) echo "log line" ;;
esac
"#
    );
    let nix = dir.join("nix");
    std::fs::write(&nix, script).unwrap();
    std::fs::set_permissions(&nix, std::fs::Permissions::from_mode(0o755)).unwrap();
    wait_until_executable(&nix);
    nix
}

fn bamix(dir: &Path, nix: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_bamix"));
    c.arg("run")
        .arg(JOB)
        .arg("--nix-bin")
        .arg(nix)
        .arg("--work-dir")
        .arg(dir.join("work"));
    c
}

#[test]
fn run_builds_then_executes_with_args_and_stdin() {
    let tmp = tempfile::tempdir().unwrap();
    let nix = fake_nix(tmp.path(), 0);
    let mut child = bamix(tmp.path(), &nix)
        .args(["--", "one", "two"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"piped input\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // stdout carries only the program's output; build chatter is on stderr
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "built program, args: one two\npiped input\n"
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("fake building") && err.contains("built:"),
        "{err}"
    );
}

#[test]
fn failed_build_exits_1_and_does_not_run() {
    let tmp = tempfile::tempdir().unwrap();
    let nix = fake_nix(tmp.path(), 1);
    let out = bamix(tmp.path(), &nix).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("BUILD FAILED") && !err.contains("== running"),
        "{err}"
    );
    assert!(out.stdout.is_empty());
}

#[test]
fn missing_spec_file_exits_2() {
    let out = Command::new(env!("CARGO_BIN_EXE_bamix"))
        .args(["build", "/definitely/not/here.yaml"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("failed to read"));
}

#[test]
fn build_json_prints_the_outcome_on_stdout() {
    let tmp = tempfile::tempdir().unwrap();
    let nix = fake_nix(tmp.path(), 0);
    let out = Command::new(env!("CARGO_BIN_EXE_bamix"))
        .args(["build", JOB, "--json", "--nix-bin"])
        .arg(&nix)
        .arg("--work-dir")
        .arg(tmp.path().join("work"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["status"], "succeeded");
    assert_eq!(
        json["out_path"],
        tmp.path().join("out").display().to_string()
    );
}

#[test]
fn build_links_the_result_and_run_does_not() {
    let tmp = tempfile::tempdir().unwrap();
    let nix = fake_nix(tmp.path(), 0);
    let build_args = || std::fs::read_to_string(tmp.path().join("build.args")).unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_bamix"))
        .args(["build", JOB, "--nix-bin"])
        .arg(&nix)
        .arg("--work-dir")
        .arg(tmp.path().join("work"))
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(build_args().trim_end().ends_with("--out-link result"));
    assert!(String::from_utf8_lossy(&out.stderr).contains("result:  ./result -> "));

    assert!(bamix(tmp.path(), &nix).output().unwrap().status.success());
    assert!(build_args().trim_end().ends_with("--no-link"));
}

#[test]
fn render_writes_the_generated_files() {
    let tmp = tempfile::tempdir().unwrap();
    let out_dir = tmp.path().join("rendered");
    let out = Command::new(env!("CARGO_BIN_EXE_bamix"))
        .args(["render", JOB, "--out"])
        .arg(&out_dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let nix = std::fs::read_to_string(out_dir.join("default.nix")).unwrap();
    assert!(nix.contains("pkgs.fetchgit") && nix.contains("pkgs.gnumake"));
    assert_eq!(
        std::fs::read_to_string(out_dir.join("build.sh"))
            .unwrap()
            .trim(),
        "make"
    );
    assert!(out_dir.join("install.sh").exists());
}

#[test]
fn spec_flags_are_rejected_for_job_files() {
    let tmp = tempfile::tempdir().unwrap();
    let nix = fake_nix(tmp.path(), 0);
    let out = Command::new(env!("CARGO_BIN_EXE_bamix"))
        .args(["build", JOB, "--lib", "zlib", "--env", "A=b", "--nix-bin"])
        .arg(&nix)
        .arg("--work-dir")
        .arg(tmp.path().join("work"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("--env, --lib") || err.contains("--lib, --env"),
        "{err}"
    );
    assert!(err.contains("repository URL"), "{err}");
    assert!(
        !tmp.path().join("work").exists(),
        "nothing should have been built"
    );
}

#[test]
fn a_program_killed_by_a_signal_gives_128_plus_the_signal() {
    let tmp = tempfile::tempdir().unwrap();
    let nix = fake_nix_with_program(tmp.path(), 0, "#!/bin/sh\nkill -9 $$\n");
    let out = bamix(tmp.path(), &nix).output().unwrap();
    assert_eq!(out.status.code(), Some(137));
}
