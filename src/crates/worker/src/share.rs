//! The results this worker signs and offers to its clients, in the terms of a Nix binary cache.

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::Mutex;

use anyhow::{Context, Result};
use common::ClosureEntry;
use tokio::process::{Child, Command};

use crate::nixjson;
use crate::runner::{RunOptions, nix_cmd, nix_output, path_info};

/// Paths signed per `nix store sign` call, to stay well below argument length limits.
const SIGN_BATCH: usize = 100;

pub async fn sign(opts: &RunOptions, key: &Path, closure: &[ClosureEntry]) -> Result<()> {
    let key = key.to_string_lossy();
    for batch in closure.chunks(SIGN_BATCH) {
        let mut args = vec!["store", "sign", "--key-file", &key];
        args.extend(batch.iter().map(|e| e.path.as_str()));
        nix_output(opts, &args)
            .await
            .context("signing paths failed")?;
    }
    Ok(())
}

/// Store paths that may be fetched, keyed by their hash part.
#[derive(Default)]
pub struct Shared(Mutex<HashMap<String, String>>);

impl Shared {
    pub fn add(&self, closure: &[ClosureEntry]) {
        let mut paths = self.0.lock().expect("not poisoned");
        for entry in closure {
            if let Some(hash) = hash_part(&entry.path) {
                paths.insert(hash.to_string(), entry.path.clone());
            }
        }
    }

    pub fn path(&self, hash: &str) -> Option<String> {
        self.0.lock().expect("not poisoned").get(hash).cloned()
    }
}

fn hash_part(path: &str) -> Option<&str> {
    Some(path.strip_prefix("/nix/store/")?.split_once('-')?.0)
}

/// The `.narinfo` text of a store path, and the size of its NAR.
pub async fn narinfo(opts: &RunOptions, hash: &str, path: &str) -> Result<(String, u64)> {
    let json = path_info(opts, &[], path).await?;
    nixjson::parse_narinfo(&json, &format!("nar/{hash}.nar"), path)
}

/// Starts writing the NAR of `path` to the child's stdout.
pub fn dump(opts: &RunOptions, path: &str) -> Result<Child> {
    let mut cmd: Command = nix_cmd(opts, &["store", "dump-path", path]);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("failed to run `nix store dump-path`")
}
