use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use pairing::{Record, WorkerState};
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, Semaphore};
use tokio::task::JoinSet;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::crypto::aws_lc_rs;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use tokio_rustls::rustls::version::TLS13;
use worker::runner::RunOptions;
use worker::share::Shared;

use crate::job;
use crate::proto::{self, Op, Request, Response};
use crate::share;

const MAX_CONNECTIONS: usize = 64;
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) struct Worker {
    pub(crate) state: WorkerState,
    name: String,
    pub(crate) run: RunOptions,
    /// Other workers this one may fetch from instead of building.
    pub(crate) peers: Vec<Record>,
    /// Held by the one job that is building.
    pub(crate) turn: Mutex<()>,
    pub(crate) shared: Shared,
}

/// Answers clients until the future is dropped, which also cancels their builds. `name` is
/// what they will know this worker by, `run` is how it builds for them and `peers` are paired
/// workers it may fetch results from.
pub async fn serve(
    listener: TcpListener,
    state: WorkerState,
    name: String,
    run: RunOptions,
    peers: Vec<Record>,
) -> Result<()> {
    let (cert, key) = state.tls();
    let config = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_protocol_versions(&[&TLS13])?
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(cert.to_vec())],
            PrivatePkcs8KeyDer::from(key.to_vec()).into(),
        )?;
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let worker = Arc::new(Worker {
        state,
        name,
        run,
        peers,
        turn: Mutex::new(()),
        shared: Shared::default(),
    });
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let mut connections = JoinSet::new();

    loop {
        let slot = slots.clone().acquire_owned().await?;
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(e) => {
                eprintln!("accept failed: {e}");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        let (acceptor, worker) = (acceptor.clone(), worker.clone());
        while connections.try_join_next().is_some() {}
        connections.spawn(async move {
            if let Err(e) = handle(stream, acceptor, worker).await {
                eprintln!("{peer}: {e:#}");
            }
            drop(slot);
        });
    }
}

async fn handle(stream: TcpStream, acceptor: TlsAcceptor, worker: Arc<Worker>) -> Result<()> {
    let read_request = async {
        let mut stream = BufReader::new(acceptor.accept(stream).await?);
        let request: Request = proto::receive(&mut stream, proto::MAX_REQUEST).await?;
        anyhow::Ok((stream, request))
    };
    let (mut stream, request) = tokio::time::timeout(EXCHANGE_TIMEOUT, read_request)
        .await
        .context("timed out")??;

    let response = match request.op {
        Op::Build {
            token,
            spec,
            timeout_secs,
        } if request.version == proto::VERSION => {
            job::run(&mut stream, &worker, &token, &spec, timeout_secs).await
        }
        Op::PathInfo { token, hash } if request.version == proto::VERSION => {
            share::path_info(&worker, &token, &hash).await
        }
        Op::Nar { token, hash } if request.version == proto::VERSION => {
            match share::send_nar(&mut stream, &worker, &token, &hash).await {
                // Bytes may already be on the wire, so only an early refusal is answered.
                Ok(()) => return Ok(()),
                Err(share::Refused::Before(e)) => Err(e),
                Err(share::Refused::During(e)) => return Err(e),
            }
        }
        _ => answer(&worker, request),
    };
    let response = response.unwrap_or_else(|e| Response::Error {
        message: format!("{e:#}"),
    });
    job::reply(&mut stream, &response).await?;
    tokio::time::timeout(EXCHANGE_TIMEOUT, stream.shutdown())
        .await
        .context("timed out")??;
    Ok(())
}

fn answer(worker: &Worker, request: Request) -> Result<Response> {
    if request.version != proto::VERSION {
        bail!(
            "protocol version {} is not supported (worker speaks {})",
            request.version,
            proto::VERSION
        );
    }
    match request.op {
        Op::Pair { secret, client } => {
            let Some(token) = worker.state.redeem(&secret, &client)? else {
                bail!("pairing code is wrong, expired or already used");
            };
            eprintln!("paired with {client}");
            Ok(Response::Paired {
                name: worker.name.clone(),
                public_key: worker.state.public_key().to_string(),
                token,
            })
        }
        Op::Ping { token } => {
            if !worker.state.is_token(&token)? {
                bail!("not authorized; pair again");
            }
            Ok(Response::Pong {
                name: worker.name.clone(),
            })
        }
        Op::Build { .. } | Op::PathInfo { .. } | Op::Nar { .. } => bail!("unexpected request"),
    }
}
