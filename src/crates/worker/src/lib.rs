//! Runs a `JobSpec` through `nix build` on this machine.
//!
//! - `runner`: work directory, process supervision, log streaming, timeouts
//! - `cache`: signing and pushing results to the binary cache
//! - `nixjson`: parsers for the output of nix commands

pub mod cache;
pub mod nixjson;
pub mod runner;
