//! The worker's side of fetching a result.

use anyhow::{Context, Error, Result, bail};
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::timeout;
use worker::share::{dump, narinfo};

use crate::job::reply;
use crate::proto::{Response, SILENCE};
use crate::server::Worker;

const CHUNK: usize = 64 * 1024;

pub(crate) enum Refused {
    /// Nothing was sent yet.
    Before(Error),
    During(Error),
}

fn shared_path(worker: &Worker, token: &str, hash: &str) -> Result<Option<String>> {
    if !worker.state.is_token(token)? {
        bail!("not authorized; pair again");
    }
    Ok(worker.shared.path(hash))
}

pub(crate) async fn path_info(worker: &Worker, token: &str, hash: &str) -> Result<Response> {
    let narinfo = match shared_path(worker, token, hash)? {
        Some(path) => Some(narinfo(&worker.run, hash, &path).await?.0),
        None => None,
    };
    Ok(Response::PathInfo { narinfo })
}

pub(crate) async fn send_nar(
    to: &mut (impl AsyncWrite + Unpin),
    worker: &Worker,
    token: &str,
    hash: &str,
) -> Result<(), Refused> {
    let prepare = async {
        let Some(path) = shared_path(worker, token, hash)? else {
            bail!("this worker does not offer {hash}");
        };
        let (_, size) = narinfo(&worker.run, hash, &path).await?;
        anyhow::Ok((size, dump(&worker.run, &path)?))
    };
    let (size, mut child) = prepare.await.map_err(Refused::Before)?;

    let stream = async {
        reply(to, &Response::Nar { size }).await?;
        let mut nar = child.stdout.take().context("stdout is piped")?;
        let mut chunk = vec![0; CHUNK];
        loop {
            let n = nar.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            timeout(SILENCE, to.write_all(&chunk[..n]))
                .await
                .context("the client stopped reading")??;
        }
        if !child.wait().await?.success() {
            bail!("`nix store dump-path` failed");
        }
        timeout(SILENCE, to.shutdown())
            .await
            .context("the client stopped reading")??;
        Ok(())
    };
    stream.await.map_err(Refused::During)
}
