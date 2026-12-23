//! Runs a `JobSpec` through `nix build` on this machine.
//!
//! - `runner`: work directory, process supervision, log streaming, timeouts
//! - `roots`: GC roots that keep results alive
//! - `share`: signing results and serving them to clients
//! - `nixjson`: parsers for the output of nix commands

pub mod nixjson;
pub mod roots;
pub mod runner;
pub mod share;
