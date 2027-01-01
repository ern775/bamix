use std::collections::BTreeMap;

use anyhow::{Result, bail};
use common::ProjectNix;
use serde::{Deserialize, Serialize};

/// What to build and how. Also the format of a repo's own `bamix.yaml` override file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct BuildPlan {
    pub native_build_inputs: Vec<String>,
    pub build_inputs: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cargo_vendor: bool,
    pub go_vendor: bool,
    pub python_vendor: bool,
    pub node_vendor: bool,
    pub configure: String,
    pub build: String,
    pub check: String,
    pub install: String,
    /// Set by detection only; `bamix.yaml` cannot ask for it.
    #[serde(skip)]
    pub project_nix: Option<ProjectNix>,
}

impl BuildPlan {
    pub fn ensure_useful(&self, origin: &str) -> Result<()> {
        if self.build.trim().is_empty() && self.install.trim().is_empty() {
            bail!("{origin} sets neither `build` nor `install`, so nothing would be built");
        }
        Ok(())
    }
}

/// A dependency guessed from build files. It is shown to the user and only added on request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DepHint {
    pub attr: String,
    pub native: bool,
    pub reason: String,
}

#[derive(Debug)]
pub struct Analysis {
    /// Which provider (or `bamix.yaml`) produced the plan.
    pub provider: String,
    pub plan: BuildPlan,
    pub notes: Vec<String>,
    pub hints: Vec<DepHint>,
}
