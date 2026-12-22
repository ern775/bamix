//! The worker's state directory: signing key, TLS certificate and the tokens it has issued.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use rcgen::{CertifiedKey, generate_simple_self_signed};
use sha2::{Digest, Sha256};

use crate::files::{lock_dir, read_optional, write_private};
use crate::record::{Record, check_name};

/// SHA-256 of each client's token. The tokens themselves are not kept.
type Clients = BTreeMap<String, String>;

const CODE_LIFETIME: Duration = Duration::from_secs(600);
/// Hex characters of the certificate fingerprint carried in a pairing code (128 bits).
pub const CODE_PIN_LEN: usize = 32;

/// The one outstanding pairing code. A new one replaces it.
#[derive(serde::Serialize, serde::Deserialize)]
struct Code {
    secret_hash: String,
    expires: u64,
}

pub struct WorkerState {
    dir: PathBuf,
    public_key: String,
    fingerprint: String,
    tls: Tls,
}

impl WorkerState {
    /// Loads the identity in `dir`, creating whatever is missing.
    pub fn open(dir: &Path, nix_bin: &Path) -> Result<Self> {
        let _lock = lock_dir(dir)?;
        let public_key = signing_key(dir, nix_bin)?;
        let tls = certificate(dir)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            public_key,
            fingerprint: hex(&Sha256::digest(&tls.cert)),
            tls,
        })
    }

    pub fn public_key(&self) -> &str {
        &self.public_key
    }

    pub fn signing_key_file(&self) -> PathBuf {
        self.dir.join("signing.secret")
    }

    /// DER certificate and PKCS#8 private key.
    pub fn tls(&self) -> (&[u8], &[u8]) {
        (&self.tls.cert, &self.tls.key)
    }

    /// Creates a single-use code that lets one client pair.
    pub fn new_code(&self) -> Result<String> {
        let secret = hex(&random::<8>()?);
        let code = Code {
            secret_hash: digest(&secret),
            expires: (now()? + CODE_LIFETIME).as_secs(),
        };
        let _lock = lock_dir(&self.dir)?;
        write_private(&self.dir.join("code.json"), &serde_json::to_vec(&code)?)?;
        Ok(format!("{}-{secret}", &self.fingerprint[..CODE_PIN_LEN]))
    }

    /// Exchanges the secret part of a pairing code for a token. `None` if it is wrong,
    /// expired or already used.
    pub fn redeem(&self, secret: &str, client: &str) -> Result<Option<String>> {
        check_name(client)?;
        let _lock = lock_dir(&self.dir)?;
        let file = self.dir.join("code.json");
        let Some(text) = read_optional(&file)? else {
            return Ok(None);
        };
        let code: Code = serde_json::from_str(&text).context("invalid code.json")?;
        if code.expires < now()?.as_secs() || code.secret_hash != digest(secret) {
            return Ok(None);
        }
        std::fs::remove_file(&file)?;
        self.issue(client).map(Some)
    }

    pub fn is_token(&self, token: &str) -> Result<bool> {
        let hash = digest(token);
        Ok(clients(&self.dir)?.values().any(|h| *h == hash))
    }

    /// The caller holds the directory lock.
    fn issue(&self, client: &str) -> Result<String> {
        let token = hex(&random::<32>()?);
        let mut clients = clients(&self.dir)?;
        clients.insert(client.to_string(), digest(&token));
        save_clients(&self.dir, &clients)?;
        Ok(token)
    }

    /// Issues a token for `client`, replacing any earlier one, and returns the record to give
    /// to that client.
    pub fn export(&self, client: &str, name: &str, address: &str) -> Result<Record> {
        check_name(client)?;
        let _lock = lock_dir(&self.dir)?;
        Record::new(
            name.to_string(),
            address,
            self.fingerprint.clone(),
            self.public_key.clone(),
            self.issue(client)?,
        )
    }

    pub fn clients(&self) -> Result<Vec<String>> {
        Ok(clients(&self.dir)?.into_keys().collect())
    }

    pub fn revoke(&self, client: &str) -> Result<()> {
        let _lock = lock_dir(&self.dir)?;
        let mut clients = clients(&self.dir)?;
        if clients.remove(client).is_none() {
            bail!("no client named {client:?}");
        }
        save_clients(&self.dir, &clients)
    }
}

fn digest(secret: &str) -> String {
    hex(&Sha256::digest(secret.as_bytes()))
}

fn now() -> Result<Duration> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?)
}

fn clients(dir: &Path) -> Result<Clients> {
    match read_optional(&dir.join("clients.json"))? {
        Some(text) => serde_json::from_str(&text).context("invalid clients.json"),
        None => Ok(Clients::new()),
    }
}

fn save_clients(dir: &Path, clients: &Clients) -> Result<()> {
    write_private(
        &dir.join("clients.json"),
        &serde_json::to_vec_pretty(clients)?,
    )
}

/// Returns the public key. The key name is random because Nix tells trusted keys apart by name.
fn signing_key(dir: &Path, nix_bin: &Path) -> Result<String> {
    let secret_file = dir.join("signing.secret");
    if read_optional(&secret_file)?.is_none() {
        let name = format!("bamix-{}", hex(&random::<8>()?));
        let secret = nix_key(nix_bin, &["generate-secret", "--key-name", &name], None)?;
        write_private(&secret_file, secret.as_bytes())?;
    }
    nix_key(nix_bin, &["convert-secret-to-public"], Some(&secret_file))
}

fn nix_key(nix_bin: &Path, args: &[&str], stdin: Option<&Path>) -> Result<String> {
    let stdin = match stdin {
        Some(path) => Stdio::from(File::open(path)?),
        None => Stdio::null(),
    };
    let out = Command::new(nix_bin)
        .args(["--extra-experimental-features", "nix-command", "key"])
        .args(args)
        .stdin(stdin)
        .output()
        .with_context(|| format!("cannot run {}", nix_bin.display()))?;
    if !out.status.success() {
        bail!(
            "`nix key {}` failed: {}",
            args[0],
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8(out.stdout)?.trim().to_string())
}

/// Key and certificate share one file, so they cannot
/// get out of step. Clients pin the certificate, so its names are never checked.
fn certificate(dir: &Path) -> Result<Tls> {
    let file = dir.join("tls.json");
    let tls: Tls = match read_optional(&file)? {
        Some(text) => serde_json::from_str(&text).context("invalid tls.json")?,
        None => {
            let CertifiedKey { cert, signing_key } =
                generate_simple_self_signed(vec!["bamix".to_string()])?;
            let tls = Tls {
                cert: cert.der().to_vec(),
                key: signing_key.serialize_der(),
            };
            write_private(&file, &serde_json::to_vec(&tls)?)?;
            tls
        }
    };
    Ok(tls)
}

/// DER encoded.
#[derive(serde::Serialize, serde::Deserialize)]
struct Tls {
    cert: Vec<u8>,
    key: Vec<u8>,
}

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut buf = [0; N];
    File::open("/dev/urandom")?.read_exact(&mut buf)?;
    Ok(buf)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
