use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

pub const VERSION: u32 = 1;
const MAX_MESSAGE: u64 = 4096;

#[derive(Serialize, Deserialize)]
pub struct Request {
    pub version: u32,
    #[serde(flatten)]
    pub op: Op,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Op {
    Pair { secret: String, client: String },
    Ping { token: String },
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

pub async fn receive<T: DeserializeOwned>(from: &mut (impl AsyncRead + Unpin)) -> Result<T> {
    let mut line = Vec::new();
    BufReader::new(from.take(MAX_MESSAGE))
        .read_until(b'\n', &mut line)
        .await?;
    if line.last() != Some(&b'\n') {
        bail!("connection closed or message too long");
    }
    serde_json::from_slice(&line).context("malformed message")
}
