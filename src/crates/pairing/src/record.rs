use std::net::{IpAddr, SocketAddr};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

pub const DEFAULT_PORT: u16 = 7447;
const VERSION: u32 = 1;

/// Everything a client needs to use one worker. It contains an access token, so treat the
/// exported file as a secret.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub version: u32,
    pub name: String,
    /// `host:port`
    pub address: String,
    /// SHA-256 of the worker's TLS certificate, hex.
    pub fingerprint: String,
    /// Nix public key the worker signs results with.
    pub public_key: String,
    pub token: String,
}

impl Record {
    pub(crate) fn new(
        name: String,
        address: &str,
        fingerprint: String,
        public_key: String,
        token: String,
    ) -> Result<Self> {
        let record = Self {
            version: VERSION,
            name,
            address: with_default_port(address),
            fingerprint,
            public_key,
            token,
        };
        record.validate()?;
        Ok(record)
    }

    /// Records come from files another machine wrote, and `public_key` ends up in a Nix
    /// setting where whitespace would add a second key.
    pub fn validate(&self) -> Result<()> {
        if self.version != VERSION {
            bail!("unsupported record version {}", self.version);
        }
        check_name(&self.name)?;
        let port = self
            .address
            .rsplit_once(':')
            .map(|(h, p)| (h, p.parse::<u16>()));
        if !matches!(port, Some((h, Ok(_))) if !h.is_empty())
            || self.address.chars().any(|c| c.is_whitespace() || c == '/')
        {
            bail!("invalid address {:?}", self.address);
        }
        if !is_hex(&self.fingerprint, 64) {
            bail!("invalid certificate fingerprint");
        }
        if !is_hex(&self.token, 64) {
            bail!("invalid token");
        }
        let key_ok = self.public_key.split_once(':').is_some_and(|(n, k)| {
            check_name(n).is_ok()
                && !k.is_empty()
                && k.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '='))
        });
        if !key_ok {
            bail!("invalid public key");
        }
        Ok(())
    }
}

pub(crate) fn check_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 100
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'));
    if !ok {
        bail!("invalid name {name:?} (letters, digits, `_`, `-`, `.`)");
    }
    Ok(())
}

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn with_default_port(address: &str) -> String {
    if address.parse::<SocketAddr>().is_ok() {
        return address.to_string();
    }
    match address.parse::<IpAddr>() {
        Ok(ip) => SocketAddr::new(ip, DEFAULT_PORT).to_string(),
        Err(_) if address.contains(':') => address.to_string(),
        Err(_) => format!("{address}:{DEFAULT_PORT}"),
    }
}

#[cfg(test)]
pub(crate) fn sample(name: &str, address: &str) -> Record {
    Record::new(
        name.into(),
        address,
        "a".repeat(64),
        "bamix-1:AAAA+/=".into(),
        "b".repeat(64),
    )
    .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_port_is_added_only_when_missing() {
        for (given, want) in [
            ("10.0.0.2", "10.0.0.2:7447"),
            ("box", "box:7447"),
            ("box:9", "box:9"),
            ("::1", "[::1]:7447"),
            ("[::1]:9", "[::1]:9"),
        ] {
            assert_eq!(with_default_port(given), want);
        }
    }

    #[test]
    fn rejects_values_that_could_smuggle_settings() {
        let good = sample("box", "box");
        let bad = [
            Record {
                public_key: "a:AAAA evil:BBBB".into(),
                ..good.clone()
            },
            Record {
                name: "../x".into(),
                ..good.clone()
            },
            Record {
                address: "box".into(),
                ..good.clone()
            },
            Record {
                address: "http://box:1".into(),
                ..good.clone()
            },
            Record {
                fingerprint: "zz".into(),
                ..good.clone()
            },
            Record {
                version: 2,
                ..good.clone()
            },
        ];
        assert!(bad.iter().all(|r| r.validate().is_err()));
    }
}
