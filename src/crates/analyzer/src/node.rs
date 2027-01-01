//! What `package.json` says is needed to build a Node project.

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Package {
    #[serde(default)]
    dependencies: BTreeMap<String, Value>,
    #[serde(default)]
    optional_dependencies: BTreeMap<String, Value>,
    #[serde(default)]
    peer_dependencies: BTreeMap<String, Value>,
    #[serde(default)]
    dev_dependencies: BTreeMap<String, Value>,
    #[serde(default)]
    scripts: BTreeMap<String, Value>,
    bin: Option<Value>,
    directories: Option<BTreeMap<String, Value>>,
    workspaces: Option<Value>,
}

/// Refuses what cannot be built without fetching packages.
pub fn check(package_json: &str) -> Result<()> {
    let p: Package = serde_json::from_str(package_json).context("package.json is invalid")?;
    if p.workspaces.is_some() {
        bail!("it uses workspaces, which are not supported yet");
    }
    if !(p.dependencies.is_empty()
        && p.optional_dependencies.is_empty()
        && p.peer_dependencies.is_empty())
    {
        bail!("it has dependencies, which are not supported yet");
    }
    if p.scripts.contains_key("build") && !p.dev_dependencies.is_empty() {
        bail!("its build script needs devDependencies, which are not supported yet");
    }
    if p.bin.is_none() && !p.directories.is_some_and(|d| d.contains_key("bin")) {
        bail!("package.json names no program (`bin`)");
    }
    Ok(())
}
