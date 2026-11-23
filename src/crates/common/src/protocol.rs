//! Wire protocol and shared result types (Phase 6.1).
//!
//! Everything the dispatcher, workers and CLI exchange is defined here so they cannot drift
//! apart. Messages are JSON with a `type` tag; the first message on every connection is a
//! `Hello` carrying `PROTOCOL_VERSION`, and the peers refuse to talk on a mismatch.

use std::fmt;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::spec::JobSpec;

pub const PROTOCOL_VERSION: u32 = 1;

// ---------------------------------------------------------------------------------------
// Identifiers and secrets
// ---------------------------------------------------------------------------------------

macro_rules! id_type {
    ($name:ident) => {
        /// Time-ordered (UUIDv7) identifier issued by the dispatcher.
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(Uuid);

        impl $name {
            pub fn new() -> Self {
                Self(Uuid::now_v7())
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }

        impl std::str::FromStr for $name {
            type Err = uuid::Error;
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Uuid::parse_str(s).map(Self)
            }
        }
    };
}

id_type!(JobId);
id_type!(WorkerId);

/// A string that never appears in `Debug` output (auth tokens in logs are a classic leak).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(pub String);

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

// ---------------------------------------------------------------------------------------
// Build results (moved here from the worker so the dispatcher can use them)
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClosureEntry {
    pub path: String,
    pub nar_size: Option<u64>,
    pub references: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildSuccess {
    pub job_id: String,
    pub out_path: String,
    pub drv_path: Option<String>,
    pub closure: Vec<ClosureEntry>,
    pub closure_nar_size: u64,
    pub build_secs: f64,
    /// Cache this result was pushed to, if any.
    pub pushed_to: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildFailure {
    pub job_id: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub drv_path: Option<String>,
    pub log_tail: Vec<String>,
    pub build_secs: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum BuildOutcome {
    Succeeded(BuildSuccess),
    Failed(BuildFailure),
}

// ---------------------------------------------------------------------------------------
// Job state machine
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Queued,
    Assigned,
    Running,
    Succeeded,
    Failed,
    Cancelled,
    /// The worker disappeared. Not final: the dispatcher either retries (`Queued`) or gives
    /// up (`Failed`) depending on the retry policy (Phase 8).
    Lost,
}

impl JobState {
    pub const ALL: [JobState; 7] = [
        JobState::Queued,
        JobState::Assigned,
        JobState::Running,
        JobState::Succeeded,
        JobState::Failed,
        JobState::Cancelled,
        JobState::Lost,
    ];

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Cancelled)
    }

    pub fn can_transition_to(self, next: JobState) -> bool {
        use JobState::*;
        matches!(
            (self, next),
            (Queued, Assigned | Cancelled)
                // worker declined or vanished before starting: back in the queue
                | (Assigned, Running | Queued | Cancelled | Lost)
                | (Running, Succeeded | Failed | Cancelled | Lost)
                // retry, or give up
                | (Lost, Queued | Failed)
        )
    }
}

// ---------------------------------------------------------------------------------------
// Messages
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkerInfo {
    pub hostname: String,
    pub cores: u32,
    pub mem_bytes: u64,
    /// Nix system string, e.g. `x86_64-linux`.
    pub system: String,
    /// Nix system features, e.g. `kvm`, `big-parallel`.
    pub features: Vec<String>,
    /// Filled by the Phase 6 benchmark; lets the scheduler weigh workers.
    pub bench_score: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkerToDispatcher {
    Hello {
        protocol_version: u32,
        token: Secret,
        info: WorkerInfo,
    },
    Heartbeat {
        running: Vec<JobId>,
    },
    JobStarted {
        job_id: JobId,
    },
    /// `seq` is per job and starts at 0, so the dispatcher can order and de-duplicate chunks.
    JobLog {
        job_id: JobId,
        seq: u64,
        lines: Vec<String>,
    },
    JobFinished {
        job_id: JobId,
        outcome: BuildOutcome,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DispatcherToWorker {
    Welcome {
        protocol_version: u32,
        worker_id: WorkerId,
    },
    Rejected {
        reason: String,
    },
    AssignJob {
        job_id: JobId,
        attempt: u32,
        spec: Box<JobSpec>,
    },
    CancelJob {
        job_id: JobId,
    },
}

/// Both sides call this on the peer's `Hello`/`Welcome` version.
pub fn check_protocol_version(theirs: u32) -> Result<(), String> {
    if theirs == PROTOCOL_VERSION {
        Ok(())
    } else {
        Err(format!(
            "protocol version mismatch: peer speaks {theirs}, this build speaks {PROTOCOL_VERSION}"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::hello;

    fn info() -> WorkerInfo {
        WorkerInfo {
            hostname: "laptop".into(),
            cores: 8,
            mem_bytes: 16 << 30,
            system: "x86_64-linux".into(),
            features: vec!["kvm".into()],
            bench_score: None,
        }
    }

    #[test]
    fn job_ids_are_v7_and_roundtrip() {
        let id = JobId::new();
        assert_eq!(id.0.get_version_num(), 7);
        assert_eq!(id.to_string().parse::<JobId>().unwrap(), id);
        let json = serde_json::to_string(&id).unwrap();
        assert_eq!(json, format!("\"{id}\""));
        assert!("not-a-uuid".parse::<JobId>().is_err());
    }

    #[test]
    fn secret_is_redacted_but_serializes() {
        let s = Secret("hunter2".into());
        assert!(!format!("{s:?}").contains("hunter2"));
        let msg = WorkerToDispatcher::Hello {
            protocol_version: PROTOCOL_VERSION,
            token: s,
            info: info(),
        };
        assert!(!format!("{msg:?}").contains("hunter2"));
        assert!(serde_json::to_string(&msg).unwrap().contains("hunter2"));
    }

    #[test]
    fn worker_messages_roundtrip() {
        let job_id = JobId::new();
        let msgs = vec![
            WorkerToDispatcher::Hello {
                protocol_version: 1,
                token: Secret("t".into()),
                info: info(),
            },
            WorkerToDispatcher::Heartbeat {
                running: vec![job_id],
            },
            WorkerToDispatcher::JobStarted { job_id },
            WorkerToDispatcher::JobLog {
                job_id,
                seq: 3,
                lines: vec!["a".into(), "b".into()],
            },
            WorkerToDispatcher::JobFinished {
                job_id,
                outcome: BuildOutcome::Failed(BuildFailure {
                    job_id: "x".into(),
                    exit_code: Some(1),
                    timed_out: false,
                    drv_path: None,
                    log_tail: vec!["boom".into()],
                    build_secs: 1.5,
                }),
            },
        ];
        for m in msgs {
            let json = serde_json::to_string(&m).unwrap();
            let back: WorkerToDispatcher = serde_json::from_str(&json).unwrap();
            assert_eq!(serde_json::to_string(&back).unwrap(), json);
        }
    }

    #[test]
    fn dispatcher_messages_roundtrip() {
        let job_id = JobId::new();
        let msgs = vec![
            DispatcherToWorker::Welcome {
                protocol_version: 1,
                worker_id: WorkerId::new(),
            },
            DispatcherToWorker::Rejected {
                reason: "bad token".into(),
            },
            DispatcherToWorker::AssignJob {
                job_id,
                attempt: 2,
                spec: Box::new(hello()),
            },
            DispatcherToWorker::CancelJob { job_id },
        ];
        for m in msgs {
            let json = serde_json::to_string(&m).unwrap();
            let back: DispatcherToWorker = serde_json::from_str(&json).unwrap();
            assert_eq!(serde_json::to_string(&back).unwrap(), json);
        }
    }

    #[test]
    fn wire_format_is_tagged_snake_case() {
        let json = serde_json::to_value(DispatcherToWorker::CancelJob {
            job_id: JobId::new(),
        })
        .unwrap();
        assert_eq!(json["type"], "cancel_job");
        let outcome = serde_json::to_value(BuildOutcome::Failed(BuildFailure {
            job_id: "x".into(),
            exit_code: None,
            timed_out: true,
            drv_path: None,
            log_tail: vec![],
            build_secs: 0.0,
        }))
        .unwrap();
        assert_eq!(outcome["status"], "failed");
        assert!(serde_json::from_str::<DispatcherToWorker>(r#"{"type":"bogus"}"#).is_err());
    }

    #[test]
    fn version_check() {
        check_protocol_version(PROTOCOL_VERSION).unwrap();
        assert!(
            check_protocol_version(PROTOCOL_VERSION + 1)
                .unwrap_err()
                .contains("mismatch")
        );
    }

    #[test]
    fn state_machine_rules() {
        use JobState::*;
        // terminal states have no way out
        for s in JobState::ALL.into_iter().filter(|s| s.is_terminal()) {
            assert!(
                JobState::ALL.iter().all(|n| !s.can_transition_to(*n)),
                "{s:?} escapes"
            );
        }
        // nothing transitions to itself
        assert!(JobState::ALL.iter().all(|s| !s.can_transition_to(*s)));
        // happy path and retry path
        assert!(Queued.can_transition_to(Assigned));
        assert!(Assigned.can_transition_to(Running));
        assert!(Running.can_transition_to(Succeeded));
        assert!(Running.can_transition_to(Lost) && Lost.can_transition_to(Queued));
        // illegal jumps
        assert!(!Queued.can_transition_to(Running));
        assert!(!Queued.can_transition_to(Succeeded));
        assert!(!Succeeded.can_transition_to(Queued));
        assert!(!Lost.can_transition_to(Running));
        // every state can reach a terminal one
        for start in JobState::ALL {
            let mut seen = vec![start];
            let mut frontier = vec![start];
            let mut reaches = start.is_terminal();
            while let Some(s) = frontier.pop() {
                for n in JobState::ALL {
                    if s.can_transition_to(n) && !seen.contains(&n) {
                        reaches |= n.is_terminal();
                        seen.push(n);
                        frontier.push(n);
                    }
                }
            }
            assert!(reaches, "{start:?} can never finish");
        }
    }
}
