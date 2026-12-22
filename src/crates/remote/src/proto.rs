use std::time::Duration;

use anyhow::{Context, Result, bail};
use common::{BuildOutcome, JobSpec};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const VERSION: u32 = 3;
pub const MAX_REQUEST: u64 = 2 * 1024 * 1024;
pub const MAX_REPLY: u64 = 16 * 1024 * 1024;
/// During a build each side sends something this often, and gives up after `SILENCE`.
pub const HEARTBEAT: Duration = Duration::from_secs(10);
pub const SILENCE: Duration = Duration::from_secs(60);

#[derive(Serialize, Deserialize)]
pub struct Request {
    pub version: u32,
    #[serde(flatten)]
    pub op: Op,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Op {
    Pair {
        secret: String,
        client: String,
    },
    Ping {
        token: String,
    },
    Build {
        token: String,
        spec: Box<JobSpec>,
        timeout_secs: u64,
    },
    PathInfo {
        token: String,
        hash: String,
    },
    Nar {
        token: String,
        hash: String,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Paired {
        name: String,
        public_key: String,
        token: String,
    },
    Pong {
        name: String,
    },
    Queued,
    Alive,
    Log {
        line: String,
    },
    Finished {
        outcome: Box<BuildOutcome>,
    },
    PathInfo {
        narinfo: Option<String>,
    },
    /// Followed by `size` bytes of NAR.
    Nar {
        size: u64,
    },
    Error {
        message: String,
    },
}

pub async fn send<T: Serialize>(to: &mut (impl AsyncWrite + Unpin), message: &T) -> Result<()> {
    let mut line = serde_json::to_vec(message)?;
    line.push(b'\n');
    to.write_all(&line).await?;
    to.flush().await?;
    Ok(())
}

pub async fn receive<T: DeserializeOwned>(
    from: &mut (impl AsyncBufRead + Unpin),
    limit: u64,
) -> Result<T> {
    let mut line = Vec::new();
    from.take(limit).read_until(b'\n', &mut line).await?;
    if line.last() != Some(&b'\n') {
        bail!("connection closed or message too long");
    }
    serde_json::from_slice(&line).context("malformed message")
}
