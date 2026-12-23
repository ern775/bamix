//! Worker and client over real TLS on localhost. `nix key` is faked.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use pairing::{Record, WorkerState};
use tokio::net::TcpListener;

fn fake_nix(dir: &Path) -> std::path::PathBuf {
    let path = dir.join("nix");
    std::fs::write(
        &path,
        "#!/bin/sh\ncase \"$*\" in\n*generate-secret*) echo bamix-t:c2VjcmV0 ;;\n*) echo bamix-t:cHVibGlj ;;\nesac\n",
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    for _ in 0..300 {
        match std::process::Command::new(&path).output() {
            Err(e) if e.raw_os_error() == Some(26) => {
                std::thread::sleep(std::time::Duration::from_millis(10))
            }
            _ => break,
        }
    }
    path
}

#[tokio::test]
async fn pair_once_then_ping_until_revoked() {
    let tmp = tempfile::tempdir().unwrap();
    let nix = fake_nix(tmp.path());
    let dir = tmp.path().join("state");
    let admin = WorkerState::open(&dir, &nix).unwrap();
    let code = admin.new_code().unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let state = WorkerState::open(&dir, &nix).unwrap();
    tokio::spawn(remote::serve(
        listener,
        state,
        "box".into(),
        Default::default(),
        Vec::new(),
    ));

    let pin = code.split_once('-').unwrap().0;
    let wrong_secret = format!("{pin}-0000000000000000");
    let error = |r: anyhow::Result<Record>| format!("{:#}", r.err().unwrap());
    let refused = error(remote::pair(&address, &wrong_secret, "laptop", None).await);
    assert!(refused.contains("wrong, expired"), "{refused}");

    let other_cert = format!("{}-{}", "0".repeat(32), code.split_once('-').unwrap().1);
    let refused = error(remote::pair(&address, &other_cert, "laptop", None).await);
    assert!(refused.contains("does not match"), "{refused}");

    let record = remote::pair(&address, &code, "laptop", None).await.unwrap();
    assert_eq!(
        (record.name.as_str(), record.fingerprint.len()),
        ("box", 64)
    );
    assert!(remote::pair(&address, &code, "other", None).await.is_err());
    remote::ping(&record).await.unwrap();

    admin.revoke("laptop").unwrap();
    let refused = format!("{:#}", remote::ping(&record).await.unwrap_err());
    assert!(refused.contains("not authorized"), "{refused}");
}
