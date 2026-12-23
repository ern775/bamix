//! How clients talk to workers: TLS with a pinned certificate, one request and one response per
//! connection, each a line of JSON.

mod client;
mod fetch;
mod forward;
mod job;
mod proto;
mod server;
mod share;

pub use client::{Progress, build, pair, ping};
pub use fetch::fetch;
pub use server::serve;
