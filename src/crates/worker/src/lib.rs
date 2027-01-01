//! Runs a `JobSpec` through `nix build` on this machine.
//!
//! - `runner`: work directory, process supervision, log streaming, timeouts
//! - `roots`: GC roots that keep results alive
//! - `share`: signing results and serving them to clients
//! - `nixlog`: the build log, from nix's structured one
//! - `nixjson`: parsers for the output of nix commands

pub mod nixjson;
mod nixlog;
pub mod roots;
pub mod runner;
pub mod share;
