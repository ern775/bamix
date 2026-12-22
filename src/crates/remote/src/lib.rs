//! How clients talk to workers: TLS with a pinned certificate, one request and one response per
//! connection, each a line of JSON.

mod client;
mod proto;
mod server;

pub use client::{pair, ping};
pub use server::serve;
