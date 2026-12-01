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

fn fake_nix(dir: &Path, build_exit: i32) -> std::path::PathBuf {
    let out = dir.join("out");
    std::fs::create_dir_all(out.join("bin")).unwrap();
    let prog = out.join("bin/hello");
    std::fs::write(&prog, "#!/bin/sh\necho \"built program, args: $*\"\ncat\n").unwrap();
    std::fs::set_permissions(&prog, std::fs::Permissions::from_mode(0o755)).unwrap();

    let out = out.display();
    let script = format!(
        r#"#!/bin/sh
case "$*" in
  *"config show"*) echo "sandbox = true" ;;
  *" path-info "*) echo '{{"{out}":{{"narSize":10,"references":[]}}}}' ;;
  *" build "*)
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
