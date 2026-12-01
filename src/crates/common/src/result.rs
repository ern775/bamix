//! What a finished build looks like. Shared so that every crate reports and reads the same
//! shape, including the JSON printed by `bamix build --json`.

use serde::{Deserialize, Serialize};

/// One store path in a build's runtime closure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClosureEntry {
    pub path: String,
    pub nar_size: Option<u64>,
    pub references: Vec<String>,
    /// Signatures nix has recorded for this path; empty for paths built locally.
    #[serde(default)]
    pub signatures: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildSuccess {
    pub job_id: String,
    pub out_path: String,
    pub drv_path: Option<String>,
    pub closure: Vec<ClosureEntry>,
    pub closure_nar_size: u64,
    pub build_secs: f64,
    /// Cache the result was pushed to, if one was configured.
    pub pushed_to: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildFailure {
    pub job_id: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub drv_path: Option<String>,
    /// End of the build log of the failed derivation.
    pub log_tail: Vec<String>,
    /// The error block nix printed (hash mismatches, missing attributes, exit reason).
    pub error: Vec<String>,
    pub build_secs: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum BuildOutcome {
    Succeeded(BuildSuccess),
    Failed(BuildFailure),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failure() -> BuildOutcome {
        BuildOutcome::Failed(BuildFailure {
            job_id: "x".into(),
            exit_code: Some(1),
            timed_out: false,
            drv_path: None,
            log_tail: vec!["boom".into()],
            error: vec!["error: Cannot build".into()],
            build_secs: 1.5,
        })
    }

    #[test]
    fn outcome_is_tagged_by_status() {
        let v = serde_json::to_value(failure()).unwrap();
        assert_eq!(v["status"], "failed");
        assert_eq!(v["exit_code"], 1);
    }

    #[test]
    fn outcome_roundtrips() {
        let json = serde_json::to_string(&failure()).unwrap();
        let back: BuildOutcome = serde_json::from_str(&json).unwrap();
        assert_eq!(serde_json::to_string(&back).unwrap(), json);
    }
}
