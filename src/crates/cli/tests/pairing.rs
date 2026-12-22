//! Export on a worker, import on a client, through the real `bamix` and `nix` binaries.
//!   cargo test -p cli --test pairing -- --ignored

use std::process::Command;

#[test]
#[ignore]
fn exported_record_can_be_added_and_revoked() {
    let tmp = tempfile::tempdir().unwrap();
    let bamix = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_bamix"))
            .args(args)
            .env("XDG_STATE_HOME", tmp.path().join("state"))
            .env("XDG_CONFIG_HOME", tmp.path().join("config"))
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let export = |client| {
        let text = bamix(&[
            "worker",
            "export",
            "--client",
            client,
            "--address",
            "10.0.0.2",
            "--name",
            "box",
        ]);
        serde_json::from_str::<serde_json::Value>(&text).unwrap()
    };

    let (first, second) = (export("laptop"), export("desktop"));
    assert_eq!(first["public_key"], second["public_key"]);
    assert_eq!(first["fingerprint"], second["fingerprint"]);
    assert_ne!(first["token"], second["token"]);

    let file = tmp.path().join("box.json");
    std::fs::write(&file, first.to_string()).unwrap();
    bamix(&["machine", "add", file.to_str().unwrap()]);
    assert_eq!(bamix(&["machine", "list"]), "box\t10.0.0.2:7447\n");

    assert_eq!(bamix(&["worker", "clients"]), "desktop\nlaptop\n");
    bamix(&["worker", "revoke", "laptop"]);
    assert_eq!(bamix(&["worker", "clients"]), "desktop\n");
}
