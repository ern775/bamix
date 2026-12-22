//! Copies a result from a worker into the local store. Nix cannot talk to a worker itself, so
//! it reads from a binary cache on localhost that forwards each request over the pinned TLS.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use pairing::Record;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Command;
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::client::{connect, receive};
use crate::proto::{Op, Response, SILENCE};

const MAX_HTTP_HEAD: u64 = 16 * 1024;
const CACHE_INFO: &str = "StoreDir: /nix/store\nWantMassQuery: 1\nPriority: 30\n";

/// Copies `path` and its closure from the worker and links it at `link`, which keeps it from
/// being garbage collected.
pub async fn fetch(record: &Record, path: &str, nix_bin: &Path, link: &Path) -> Result<()> {
    check_store_path(path)?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);

    let mut copy = nix(nix_bin);
    copy.args(["copy", "--from", &url])
        .args(["--option", "extra-trusted-public-keys", &record.public_key])
        // The port is new every time, so nothing nix remembers about it is of use.
        .args(["--option", "narinfo-cache-negative-ttl", "0"])
        .args(["--option", "narinfo-cache-positive-ttl", "0"])
        .arg(path)
        .env("no_proxy", "127.0.0.1");
    let status = tokio::select! {
        status = copy.status() => status.context("failed to run nix")?,
        served = forward(listener, record) => return served,
    };
    if !status.success() {
        bail!("copying {path} from {} failed", record.name);
    }

    let status = nix(nix_bin)
        .args(["build", path, "--out-link"])
        .arg(link)
        .status()
        .await
        .context("failed to run nix")?;
    if !status.success() {
        bail!("cannot link {path} at {}", link.display());
    }
    Ok(())
}

fn nix(bin: &Path) -> Command {
    let mut c = Command::new(bin);
    c.args(["--extra-experimental-features", "nix-command"])
        .kill_on_drop(true);
    c
}

/// The path comes from the worker and becomes a nix argument.
fn check_store_path(path: &str) -> Result<()> {
    let ok = path.strip_prefix("/nix/store/").is_some_and(|name| {
        name.len() > 33
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+-._?=".contains(&b))
    });
    if !ok {
        bail!("the worker returned an invalid store path: {path:?}");
    }
    Ok(())
}

async fn forward(listener: TcpListener, record: &Record) -> Result<()> {
    let mut requests = JoinSet::new();
    loop {
        let (stream, _) = listener.accept().await?;
        let record = record.clone();
        while requests.try_join_next().is_some() {}
        requests.spawn(async move {
            if let Err(e) = answer(stream, &record).await {
                eprintln!("fetching from {}: {e:#}", record.name);
            }
        });
    }
}

/// One HTTP request per connection.
async fn answer(stream: TcpStream, record: &Record) -> Result<()> {
    let mut stream = BufReader::new(stream);
    let mut head = (&mut stream).take(MAX_HTTP_HEAD);
    let mut request = String::new();
    head.read_line(&mut request).await?;
    let mut header = String::new();
    while head.read_line(&mut header).await? > 2 {
        header.clear();
    }

    let mut words = request.split_whitespace();
    let (Some(method), Some(target)) = (words.next(), words.next()) else {
        bail!("malformed HTTP request");
    };
    let body = method != "HEAD";
    let token = record.token.clone();

    if target == "/nix-cache-info" {
        return respond(&mut stream, "200 OK", CACHE_INFO, body).await;
    }
    if let Some(hash) = target
        .strip_prefix('/')
        .and_then(|t| t.strip_suffix(".narinfo"))
    {
        let op = Op::PathInfo {
            token,
            hash: hash.to_string(),
        };
        let (worker, _) = connect(&record.address, &record.fingerprint, op).await?;
        return match receive(&mut BufReader::new(worker), SILENCE).await? {
            Response::PathInfo {
                narinfo: Some(text),
            } => respond(&mut stream, "200 OK", &text, body).await,
            Response::PathInfo { narinfo: None } => {
                respond(&mut stream, "404 Not Found", "", body).await
            }
            _ => bail!("unexpected response"),
        };
    }
    let Some(hash) = target
        .strip_prefix("/nar/")
        .and_then(|t| t.strip_suffix(".nar"))
    else {
        return respond(&mut stream, "404 Not Found", "", body).await;
    };
    let op = Op::Nar {
        token,
        hash: hash.to_string(),
    };
    let (worker, _) = connect(&record.address, &record.fingerprint, op).await?;
    let mut worker = BufReader::new(worker);
    let Response::Nar { size } = receive(&mut worker, SILENCE).await? else {
        bail!("unexpected response");
    };
    write_head(&mut stream, "200 OK", size).await?;
    if body {
        // A short copy needs no check here: nix verifies the size and hash of every NAR.
        let mut nar = worker.take(size);
        let mut chunk = vec![0; 64 * 1024];
        loop {
            let n = timeout(SILENCE, nar.read(&mut chunk))
                .await
                .context("the worker stopped sending")??;
            if n == 0 {
                break;
            }
            stream.write_all(&chunk[..n]).await?;
        }
    }
    close(&mut stream).await
}

async fn write_head(to: &mut (impl AsyncWrite + Unpin), status: &str, length: u64) -> Result<()> {
    let head =
        format!("HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n");
    to.write_all(head.as_bytes()).await?;
    Ok(())
}

async fn respond(
    to: &mut (impl AsyncWrite + Unpin),
    status: &str,
    text: &str,
    body: bool,
) -> Result<()> {
    write_head(to, status, text.len() as u64).await?;
    if body {
        to.write_all(text.as_bytes()).await?;
    }
    close(to).await
}

async fn close(to: &mut (impl AsyncWrite + Unpin)) -> Result<()> {
    timeout(Duration::from_secs(10), to.shutdown())
        .await
        .context("timed out")??;
    Ok(())
}
