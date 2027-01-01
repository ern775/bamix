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

pub struct Requirements {
    /// The names in `dependencies`.
    pub dependencies: Vec<String>,
    /// The names in `devDependencies`, if a build script needs them.
    pub dev_dependencies: Vec<String>,
    /// The script that builds the project: `build:prod`, else `build`.
    pub script: Option<&'static str>,
    /// Whether the project is built with the Angular CLI.
    pub angular: bool,
    /// Whether packages have to be fetched.
    pub vendor: bool,
    /// Whether `package.json` names a program to install.
    pub program: bool,
    /// The nixpkgs attribute of the Electron the project asks for.
    pub electron: Option<String>,
}

/// Refuses what cannot be built yet.
pub fn requirements(package_json: &str) -> Result<Requirements> {
    let p: Package = serde_json::from_str(package_json).context("package.json is invalid")?;
    if p.workspaces.is_some() {
        bail!("it uses workspaces, which are not supported yet");
    }
    let program = p.bin.is_some() || p.directories.is_some_and(|d| d.contains_key("bin"));
    let electron = p
        .dev_dependencies
        .get("electron")
        .or_else(|| p.dependencies.get("electron"))
        .map(electron_attribute);
    let angular = p.dev_dependencies.contains_key("@angular/cli")
        || p.dependencies.contains_key("@angular/cli");
    let script = ["build:prod", "build"]
        .into_iter()
        .find(|s| p.scripts.contains_key(*s));
    let dev_dependencies: Vec<String> = if script.is_some() {
        p.dev_dependencies.into_keys().collect()
    } else {
        Vec::new()
    };
    let vendor = !(p.dependencies.is_empty()
        && p.optional_dependencies.is_empty()
        && p.peer_dependencies.is_empty()
        && dev_dependencies.is_empty());
    Ok(Requirements {
        dependencies: p.dependencies.into_keys().collect(),
        dev_dependencies,
        script,
        angular,
        vendor,
        program,
        electron,
    })
}

/// `electron_<major>` for a version such as `^43.0.0`, else the default `electron`.
fn electron_attribute(version: &Value) -> String {
    let major: String = version
        .as_str()
        .unwrap_or_default()
        .trim_start_matches(['^', '~', '=', 'v'])
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    if major.is_empty() {
        "electron".into()
    } else {
        format!("electron_{major}")
    }
}
