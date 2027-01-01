//! What `pyproject.toml` says is needed to build a Python project.

use anyhow::{Context, Result, bail};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct PyProject {
    project: Option<Project>,
    build_system: Option<BuildSystem>,
}

#[derive(Deserialize)]
struct Project {
    #[serde(default)]
    dependencies: Vec<String>,
    #[serde(default)]
    dynamic: Vec<String>,
}

#[derive(Deserialize)]
struct BuildSystem {
    #[serde(default)]
    requires: Vec<String>,
}

/// Build requirements that work from a plain checkout. The names are also the nixpkgs ones.
const BACKENDS: [&str; 6] = [
    "flit-core",
    "hatchling",
    "pdm-backend",
    "poetry-core",
    "setuptools",
    "wheel",
];

/// `Flit_Core >=3.2,<4` is `flit-core`.
fn name(requirement: &str) -> String {
    requirement
        .trim()
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || "-_.".contains(*c))
        .collect::<String>()
        .to_ascii_lowercase()
        .replace(['_', '.'], "-")
}

pub struct Requirements {
    /// The nixpkgs packages the project's build backend needs.
    pub backends: Vec<String>,
    pub has_dependencies: bool,
}

pub fn requirements(pyproject: &str) -> Result<Requirements> {
    let p: PyProject = toml::from_str(pyproject).context("pyproject.toml is invalid")?;
    let Some(project) = p.project else {
        bail!("pyproject.toml has no [project] table, so its dependencies are unknown");
    };
    let has_dependencies =
        !project.dependencies.is_empty() || project.dynamic.iter().any(|d| d == "dependencies");
    let requires = match p.build_system {
        Some(b) => b.requires,
        None => vec!["setuptools".into()],
    };
    let backends = requires
        .iter()
        .map(|r| {
            let name = name(r);
            if !BACKENDS.contains(&name.as_str()) {
                bail!("it needs {name:?} to build, which is not supported yet");
            }
            Ok(format!("python3Packages.{name}"))
        })
        .collect::<Result<_>>()?;
    Ok(Requirements {
        backends,
        has_dependencies,
    })
}
