//! Remote builds over real TLS on localhost. `nix` is a shell script; the job's name picks
//! what its build does.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::{BuildOutcome, JobSpec};
use pairing::{Record, WorkerState};
use remote::Progress;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use worker::runner::RunOptions;

const LIMIT: Duration = Duration::from_secs(60);

fn fake_nix(dir: &Path) -> PathBuf {
    let script = r#"#!/bin/sh
DIR='@DIR@'
case "$*" in
  *generate-secret*) echo bamix-t:c2VjcmV0 ;;
  *convert-secret*) echo bamix-t:cHVibGlj ;;
  *dump-path*) printf 'nar bytes' ;;
  *" copy "*)
    url=$(echo "$*" | sed 's/.*--from \([^ ]*\) .*/\1/')
    curl -sf "$url/@HASH@.narinfo" > "$DIR/narinfo" && curl -sf "$url/nar/@HASH@.nar" > "$DIR/nar" ;;
  *path-info*) echo '{"/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-out":{"narHash":"sha256-x","narSize":9,"references":[]}}' ;;
  *" build /nix/store/"*) ;;
  *" build "*)
    echo "$*" > "$DIR/build.args"
    url=$(echo "$*" | sed -n 's/.*extra-substituters \([^ ]*\).*/\1/p')
    [ -n "$url" ] && curl -sf "$url/@HASH@.narinfo" > "$DIR/from-peer"
    while [ "$1" != -f ]; do shift; done
    echo "compiling" >&2
    if grep -q hangs "$2"; then
      echo $$ > "$DIR/hanging.pid"
      exec sleep 60
    fi
    echo '[{"drvPath":"/nix/store/aaa.drv","outputs":{"out":"/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-out"}}]' ;;
esac
"#
    .replace("@DIR@", &dir.display().to_string())
    .replace("@HASH@", &"b".repeat(32));
    let path = dir.join("nix");
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    for _ in 0..300 {
        match std::process::Command::new(&path).output() {
            Err(e) if e.raw_os_error() == Some(26) => std::thread::sleep(Duration::from_millis(10)),
            _ => break,
        }
    }
    path
}

async fn start(dir: &Path) -> Record {
    start_with_peers(dir, Vec::new()).await
}

async fn start_with_peers(dir: &Path, peers: Vec<Record>) -> Record {
    let nix = fake_nix(dir);
    let state_dir = dir.join("state");
    let state = WorkerState::open(&state_dir, &nix).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let record = state.export("laptop", "box", &address).unwrap();
    let run = RunOptions {
        nix_bin: nix,
        work_root: dir.join("work"),
        require_sandbox: false,
        ..RunOptions::default()
    };
    tokio::spawn(remote::serve(listener, state, "box".into(), run, peers));
    record
}

fn job(name: &str) -> JobSpec {
    let mut spec = JobSpec::from_yaml(include_str!("../../../examples/hello-c/job.yaml")).unwrap();
    spec.name = name.into();
    spec
}

async fn until(mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(10), "timed out");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn streams_the_log_and_returns_the_outcome() {
    let tmp = tempfile::tempdir().unwrap();
    let record = start(tmp.path()).await;
    let mut lines = Vec::new();
    let outcome = remote::build(&record, &job("hello"), LIMIT, |p| {
        if let Progress::Log(line) = p {
            lines.push(line);
        }
    })
    .await
    .unwrap();
    let BuildOutcome::Succeeded(ok) = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(
        ok.out_path,
        "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-out"
    );
    assert_eq!(lines, ["compiling"]);
}

#[tokio::test]
async fn refuses_a_bad_token_and_a_bad_spec() {
    let tmp = tempfile::tempdir().unwrap();
    let record = start(tmp.path()).await;
    let stranger = Record {
        token: "0".repeat(64),
        ..record.clone()
    };
    for (record, spec, want) in [
        (&stranger, job("hello"), "not authorized"),
        (&record, job("../x"), "invalid job name"),
    ] {
        let refused = remote::build(record, &spec, LIMIT, |_| {}).await;
        let refused = format!("{:#}", refused.unwrap_err());
        assert!(refused.contains(want), "{refused}");
    }
}

#[tokio::test]
async fn one_job_at_a_time_and_leaving_cancels() {
    let tmp = tempfile::tempdir().unwrap();
    let record = start(tmp.path()).await;
    let pid_file = tmp.path().join("hanging.pid");

    let first = tokio::spawn({
        let record = record.clone();
        async move { remote::build(&record, &job("hangs"), LIMIT, |_| {}).await }
    });
    until(|| std::fs::read_to_string(&pid_file).is_ok_and(|p| p.ends_with('\n'))).await;
    let pid = std::fs::read_to_string(&pid_file).unwrap();

    let (tx, mut queued) = mpsc::unbounded_channel();
    let second = tokio::spawn(async move {
        remote::build(&record, &job("hello"), LIMIT, |p| {
            if let Progress::Queued = p {
                tx.send(()).unwrap();
            }
        })
        .await
    });
    queued.recv().await.unwrap();
    assert!(!second.is_finished());

    first.abort();
    let outcome = second.await.unwrap().unwrap();
    assert!(matches!(outcome, BuildOutcome::Succeeded(_)));
    let process = format!("/proc/{}/stat", pid.trim());
    until(|| std::fs::read_to_string(&process).map_or(true, |s| s.contains(") Z "))).await;
}

#[tokio::test]
async fn fetches_only_what_was_built_for_a_client() {
    let tmp = tempfile::tempdir().unwrap();
    let record = start(tmp.path()).await;
    let nix = tmp.path().join("nix");
    let link = tmp.path().join("result");
    let out = format!("/nix/store/{}-out", "b".repeat(32));

    let early = remote::fetch(&record, &out, &nix, &link).await;
    assert!(early.is_err(), "served a path no job produced");

    remote::build(&record, &job("hello"), LIMIT, |_| {})
        .await
        .unwrap();
    let stranger = Record {
        token: "0".repeat(64),
        ..record.clone()
    };
    assert!(remote::fetch(&stranger, &out, &nix, &link).await.is_err());

    remote::fetch(&record, &out, &nix, &link).await.unwrap();
    let narinfo = std::fs::read_to_string(tmp.path().join("narinfo")).unwrap();
    assert!(
        narinfo.starts_with(&format!("StorePath: {out}\n")),
        "{narinfo}"
    );
    assert_eq!(std::fs::read(tmp.path().join("nar")).unwrap(), b"nar bytes");
}

#[tokio::test]
async fn a_worker_reads_what_its_peer_built() {
    let (first, second) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let peer = start(first.path()).await;
    remote::build(&peer, &job("hello"), LIMIT, |_| {})
        .await
        .unwrap();
    let record = start_with_peers(second.path(), vec![peer.clone()]).await;

    remote::build(&record, &job("hello"), LIMIT, |_| {})
        .await
        .unwrap();
    let args = std::fs::read_to_string(second.path().join("build.args")).unwrap();
    assert!(
        args.contains(&format!("extra-trusted-public-keys {}", peer.public_key)),
        "{args}"
    );
    let narinfo = std::fs::read_to_string(second.path().join("from-peer")).unwrap();
    assert!(narinfo.starts_with("StorePath: /nix/store/"), "{narinfo}");
}

#[tokio::test]
async fn a_peer_that_refuses_is_left_out() {
    let (first, second) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let revoked = Record {
        token: "0".repeat(64),
        ..start(first.path()).await
    };
    let record = start_with_peers(second.path(), vec![revoked]).await;

    let mut lines = Vec::new();
    let outcome = remote::build(&record, &job("hello"), LIMIT, |p| {
        if let Progress::Log(line) = p {
            lines.push(line);
        }
    })
    .await
    .unwrap();
    assert!(matches!(outcome, BuildOutcome::Succeeded(_)));
    assert!(lines[0].starts_with("not using peer box"), "{lines:?}");
    let args = std::fs::read_to_string(second.path().join("build.args")).unwrap();
    assert!(!args.contains("extra-substituters"), "{args}");
}
