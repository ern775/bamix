//! The user's git configuration must not change what gets checked out, because the
//! checkout is hashed and the hash has to match what `fetchgit` computes in a clean
//! environment. This lives in its own test binary because it changes `HOME`.

use std::process::Command;

use analyzer::FetchOptions;
use analyzer::source::{fetch_checkout, resolve_rev};

#[test]
fn global_git_config_does_not_change_the_checkout() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join(".gitconfig"),
        "[core]\n\tautocrlf = true\n",
    )
    .unwrap();
    // SAFETY: this binary contains a single test, so nothing else reads the environment.
    unsafe {
        std::env::set_var("HOME", home.path());
        std::env::set_var("XDG_CONFIG_HOME", home.path().join(".config"));
    }

    let origin = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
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
            .current_dir(origin.path())
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?} failed");
    };
    git(&["init", "-q", "-b", "main", "."]);
    std::fs::write(origin.path().join("a.txt"), "line one\nline two\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "x"]);

    let url = format!("file://{}", origin.path().display());
    let opts = FetchOptions {
        allow_local: true,
        ..FetchOptions::default()
    };
    let rev = resolve_rev(&opts, &url, None).unwrap();
    let dest = tempfile::tempdir().unwrap();
    fetch_checkout(&opts, &url, &rev, dest.path()).unwrap();

    let bytes = std::fs::read(dest.path().join("a.txt")).unwrap();
    assert_eq!(
        bytes, b"line one\nline two\n",
        "autocrlf leaked into the checkout"
    );
}
