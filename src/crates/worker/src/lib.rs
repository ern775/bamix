//! Runs a `JobSpec` through `nix build` on this machine.
//!
//! - `runner`: work directory, process supervision, log streaming, timeouts
//! - `roots`: GC roots that keep results alive
//! - `cache`: signing and pushing results to the binary cache
//! - `share`: serving results to clients
//! - `nixjson`: parsers for the output of nix commands

pub mod cache;
pub mod nixjson;
pub mod roots;
pub mod runner;
pub mod share;
