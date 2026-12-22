use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use pairing::WorkerState;
use tokio::io::BufReader;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::crypto::aws_lc_rs;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use tokio_rustls::rustls::version::TLS13;

use crate::proto::{self, Op, Request, Response};

const MAX_CONNECTIONS: usize = 64;
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(10);

struct Worker {
    state: WorkerState,
    name: String,
}

/// Answers clients until the future is dropped. `name` is what they will know this worker by.
pub async fn serve(listener: TcpListener, state: WorkerState, name: String) -> Result<()> {
    let (cert, key) = state.tls();
    let config = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_protocol_versions(&[&TLS13])?
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(cert.to_vec())],
            PrivatePkcs8KeyDer::from(key.to_vec()).into(),
        )?;
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let worker = Arc::new(Worker { state, name });
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));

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
        tokio::spawn(async move {
            let exchange = tokio::time::timeout(EXCHANGE_TIMEOUT, handle(stream, acceptor, worker));
            match exchange.await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => eprintln!("{peer}: {e:#}"),
                Err(_) => eprintln!("{peer}: timed out"),
            }
            drop(slot);
        });
    }
}

async fn handle(stream: TcpStream, acceptor: TlsAcceptor, worker: Arc<Worker>) -> Result<()> {
    let mut stream = BufReader::new(acceptor.accept(stream).await?);
    let request: Request = proto::receive(&mut stream, proto::MAX_REQUEST).await?;
    let response = answer(&worker, request).unwrap_or_else(|e| Response::Error {
        message: format!("{e:#}"),
    });
    proto::send(&mut stream, &response).await?;
    tokio::io::AsyncWriteExt::shutdown(&mut stream).await?;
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
    }
}
