//! One build requested by a client. It waits for its turn, streams the log back and is
//! cancelled as soon as the client goes away.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use common::{BuildOutcome, JobSpec};
use serde::de::IgnoredAny;
use tokio::io::{AsyncBufRead, AsyncRead, AsyncWrite, BufReader};
use tokio::sync::mpsc;
use tokio::time::{Instant, interval_at, timeout};
use worker::runner::{RunOptions, run_job};
use worker::share::sign;

use crate::forward;
use crate::proto::{self, HEARTBEAT, Response, SILENCE};
use crate::server::Worker;

/// Keeps a whole failure report well below `MAX_REPLY`.
const MAX_LOG_LINE: usize = 4096;

pub(crate) async fn reply(to: &mut (impl AsyncWrite + Unpin), response: &Response) -> Result<()> {
    timeout(SILENCE, proto::send(to, response))
        .await
        .context("the client stopped reading")?
}

pub(crate) async fn run(
    stream: &mut BufReader<impl AsyncRead + AsyncWrite + Unpin>,
    worker: &Worker,
    token: &str,
    spec: &JobSpec,
    timeout_secs: u64,
) -> Result<Response> {
    if !worker.state.is_token(token)? {
        bail!("not authorized; pair again");
    }
    spec.validate()?;
    let mut opts = worker.run.clone();
    opts.timeout = opts.timeout.min(Duration::from_secs(timeout_secs));

    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    let outcome = tokio::select! {
        () = gone(&mut reader) => {
            eprintln!("client went away; {} cancelled", spec.name);
            bail!("build cancelled");
        }
        outcome = build(&mut writer, worker, spec, &opts) => outcome?,
    };
    Ok(Response::Finished {
        outcome: Box::new(outcome),
    })
}

/// Returns once the client has disconnected or stopped sending heartbeats.
async fn gone(from: &mut (impl AsyncBufRead + Unpin)) {
    while let Ok(Ok(_)) = timeout(SILENCE, proto::receive::<IgnoredAny>(from, 64)).await {}
}

async fn build(
    to: &mut (impl AsyncWrite + Unpin),
    worker: &Worker,
    spec: &JobSpec,
    opts: &RunOptions,
) -> Result<BuildOutcome> {
    let mut beat = interval_at(Instant::now() + HEARTBEAT, HEARTBEAT);
    let _turn = match worker.turn.try_lock() {
        Ok(turn) => turn,
        Err(_) => {
            reply(to, &Response::Queued).await?;
            let turn = worker.turn.lock();
            tokio::pin!(turn);
            loop {
                tokio::select! {
                    turn = &mut turn => break turn,
                    _ = beat.tick() => reply(to, &Response::Alive).await?,
                }
            }
        }
    };

    eprintln!("building {}", spec.name);
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let job = async {
        let caches = forward::reachable(&worker.peers, |why| {
            eprintln!("{why}");
            let _ = tx.send(why);
        })
        .await?;
        let mut opts = opts.clone();
        opts.substituters = caches.iter().map(|(_, s)| s.clone()).collect();
        let outcome = run_job(spec, &opts, Some(tx)).await?;
        if let BuildOutcome::Succeeded(ok) = &outcome {
            // All of it, so that the client needs to trust only this worker's key.
            let key = worker.state.signing_key_file();
            sign(&opts, &key, &ok.closure).await?;
            worker.shared.add(&ok.closure);
        }
        anyhow::Ok(outcome)
    };
    tokio::pin!(job);
    let mut outcome = loop {
        tokio::select! {
            outcome = &mut job => break outcome?,
            Some(line) = rx.recv() => reply(to, &log(line)).await?,
            _ = beat.tick() => reply(to, &Response::Alive).await?,
        }
    };
    while let Ok(line) = rx.try_recv() {
        reply(to, &log(line)).await?;
    }
    if let BuildOutcome::Failed(f) = &mut outcome {
        f.log_tail.iter_mut().chain(&mut f.error).for_each(clip);
    }
    eprintln!("finished {}", spec.name);
    Ok(outcome)
}

fn log(mut line: String) -> Response {
    clip(&mut line);
    Response::Log { line }
}

fn clip(line: &mut String) {
    if line.len() > MAX_LOG_LINE {
        let mut end = MAX_LOG_LINE;
        while !line.is_char_boundary(end) {
            end -= 1;
        }
        line.truncate(end);
    }
}
