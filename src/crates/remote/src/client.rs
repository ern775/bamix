use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use common::{BuildOutcome, JobSpec};
use pairing::{CODE_PIN_LEN, Record, with_default_port};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufRead, BufReader};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::crypto::{
    CryptoProvider, aws_lc_rs, verify_tls12_signature, verify_tls13_signature,
};
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::rustls::version::TLS13;
use tokio_rustls::rustls::{ClientConfig, DigitallySignedStruct, Error, SignatureScheme};

use crate::proto::{self, HEARTBEAT, Op, Request, Response, SILENCE};

const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(10);

/// Accepts exactly the certificate whose SHA-256 starts with `pin`. Names and expiry do not
/// matter, but the handshake signature is still checked.
#[derive(Debug)]
struct Pinned {
    pin: String,
    seen: OnceLock<String>,
    crypto: CryptoProvider,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        cert: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let fingerprint: String = Sha256::digest(cert)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if !fingerprint.starts_with(&self.pin) {
            return Err(Error::General(
                "the worker's certificate does not match".into(),
            ));
        }
        let _ = self.seen.set(fingerprint);
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        let algorithms = &self.crypto.signature_verification_algorithms;
        verify_tls12_signature(message, cert, signature, algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        let algorithms = &self.crypto.signature_verification_algorithms;
        verify_tls13_signature(message, cert, signature, algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.crypto
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Opens a connection to the worker, sends the request and returns the stream with the
/// certificate's full fingerprint.
pub(crate) async fn connect(
    address: &str,
    pin: &str,
    op: Op,
) -> Result<(TlsStream<TcpStream>, String)> {
    let verifier = Arc::new(Pinned {
        pin: pin.to_ascii_lowercase(),
        seen: OnceLock::new(),
        crypto: aws_lc_rs::default_provider(),
    });
    let config = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_protocol_versions(&[&TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(verifier.clone())
        .with_no_client_auth();
    let open = async {
        let tcp = TcpStream::connect(address)
            .await
            .with_context(|| format!("cannot connect to {address}"))?;
        let mut stream = TlsConnector::from(Arc::new(config))
            .connect(ServerName::try_from("bamix")?, tcp)
            .await
            .context("TLS handshake failed")?;
        let request = Request {
            version: proto::VERSION,
            op,
        };
        proto::send(&mut stream, &request).await?;
        anyhow::Ok(stream)
    };
    let stream = timeout(EXCHANGE_TIMEOUT, open)
        .await
        .map_err(|_| anyhow!("{address} did not answer in time"))??;
    let fingerprint = verifier.seen.get().context("no certificate seen")?.clone();
    Ok((stream, fingerprint))
}

pub(crate) async fn receive(
    from: &mut (impl AsyncBufRead + Unpin),
    wait: Duration,
) -> Result<Response> {
    let response = timeout(wait, proto::receive(from, proto::MAX_REPLY))
        .await
        .map_err(|_| anyhow!("the worker did not answer in time"))?
        .context("lost the connection to the worker")?;
    if let Response::Error { message } = response {
        bail!("worker: {message}");
    }
    Ok(response)
}

/// Sends one request and returns the response with the certificate's full fingerprint.
async fn exchange(address: &str, pin: &str, op: Op) -> Result<(Response, String)> {
    let (stream, fingerprint) = connect(address, pin, op).await?;
    let response = receive(&mut BufReader::new(stream), EXCHANGE_TIMEOUT).await?;
    Ok((response, fingerprint))
}

/// What a worker reports while a build is under way.
pub enum Progress {
    /// Another job is running; this one starts after it.
    Queued,
    Log(String),
}

/// Builds `spec` on a paired worker. The result stays there. Dropping the future, or ending
/// the process, cancels the build.
pub async fn build(
    record: &Record,
    spec: &JobSpec,
    limit: Duration,
    mut progress: impl FnMut(Progress),
) -> Result<BuildOutcome> {
    let op = Op::Build {
        token: record.token.clone(),
        spec: Box::new(spec.clone()),
        timeout_secs: limit.as_secs(),
    };
    let (stream, _) = connect(&record.address, &record.fingerprint, op).await?;
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);

    let replies = async {
        loop {
            match receive(&mut reader, SILENCE).await? {
                Response::Queued => progress(Progress::Queued),
                Response::Log { line } => progress(Progress::Log(line)),
                Response::Alive => {}
                Response::Finished { outcome } => return Ok(*outcome),
                _ => bail!("unexpected response"),
            }
        }
    };
    // A failed heartbeat is not reported here: reading the replies gives the better error.
    let heartbeats = async {
        loop {
            sleep(HEARTBEAT).await;
            if proto::send(&mut writer, &()).await.is_err() {
                return std::future::pending::<()>().await;
            }
        }
    };
    tokio::select! {
        outcome = replies => outcome,
        () = heartbeats => bail!("heartbeat stopped"),
    }
}

/// Pairs with the worker at `address` using the code it printed. `name` overrides the name the
/// worker gives itself.
pub async fn pair(address: &str, code: &str, client: &str, name: Option<&str>) -> Result<Record> {
    let address = with_default_port(address);
    let Some((pin, secret)) = code.trim().split_once('-') else {
        bail!("invalid pairing code");
    };
    if pin.len() != CODE_PIN_LEN || !pin.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("invalid pairing code");
    }
    let op = Op::Pair {
        secret: secret.to_string(),
        client: client.to_string(),
    };
    match exchange(&address, pin, op).await? {
        (
            Response::Paired {
                name: offered,
                public_key,
                token,
            },
            fingerprint,
        ) => Record::new(
            name.map_or(offered, str::to_string),
            &address,
            fingerprint,
            public_key,
            token,
        ),
        _ => bail!("unexpected response"),
    }
}

/// Checks that a paired worker is reachable and still accepts our token.
pub async fn ping(record: &Record) -> Result<()> {
    let op = Op::Ping {
        token: record.token.clone(),
    };
    match exchange(&record.address, &record.fingerprint, op).await? {
        (Response::Pong { .. }, _) => Ok(()),
        _ => bail!("unexpected response"),
    }
}
