//! The host's long-lived TLS identity: a self-signed certificate + private key,
//! identified to clients by the SHA-256 fingerprint of the certificate.

use anyhow::{bail, Context, Result};
use std::fmt;
use std::path::Path;

/// SHA-256 of a DER-encoded certificate.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fingerprint(pub [u8; 32]);

impl Fingerprint {
    pub fn of(cert_der: &[u8]) -> Self {
        let digest = ring::digest::digest(&ring::digest::SHA256, cert_der);
        let mut out = [0u8; 32];
        out.copy_from_slice(digest.as_ref());
        Fingerprint(out)
    }

    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }
}

impl fmt::Debug for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Fingerprint({})", self.to_hex())
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

/// Parses a 64-digit hex fingerprint; `:` separators and whitespace are ignored.
pub fn parse_fingerprint(s: &str) -> Result<Fingerprint> {
    let cleaned: String = s.chars().filter(|c| !c.is_whitespace() && *c != ':').collect();
    let bytes = hex::decode(&cleaned).context("fingerprint is not valid hex")?;
    let arr: [u8; 32] = bytes.try_into().map_err(|b: Vec<u8>| anyhow::anyhow!("fingerprint must be 32 bytes, got {}", b.len()))?;
    Ok(Fingerprint(arr))
}

#[derive(Clone)]
pub struct Identity {
    pub cert_der: Vec<u8>,
    /// PKCS#8 private key.
    pub key_der: Vec<u8>,
}

impl Identity {
    pub fn generate() -> Result<Self> {
        let ck = rcgen::generate_simple_self_signed(vec!["opensky".to_string()]).context("generating host certificate")?;
        Ok(Self { cert_der: ck.cert.der().to_vec(), key_der: ck.key_pair.serialize_der() })
    }

    /// Loads the identity from `dir`, creating it (and `dir`) on first use.
    /// The private key is written with mode 0600.
    pub fn load_or_generate(dir: &Path) -> Result<Self> {
        let cert_path = dir.join("host-cert.der");
        let key_path = dir.join("host-key.der");
        match (std::fs::read(&cert_path), std::fs::read(&key_path)) {
            (Ok(cert_der), Ok(key_der)) if !cert_der.is_empty() && !key_der.is_empty() => Ok(Self { cert_der, key_der }),
            (Ok(_), Err(e)) | (Err(e), Ok(_)) if e.kind() != std::io::ErrorKind::NotFound => {
                bail!("host identity in {} is unreadable: {e}", dir.display())
            }
            (Ok(_), Err(_)) | (Err(_), Ok(_)) => {
                // Half an identity is a corrupted install; refusing is safer than
                // silently minting a new one and invalidating every client's pin.
                bail!(
                    "host identity in {} is incomplete (one of host-cert.der / host-key.der is missing). \
                     Delete both files to generate a new identity; clients will need to pair again.",
                    dir.display()
                )
            }
            _ => {
                let id = Self::generate()?;
                std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
                write_private(&key_path, &id.key_der)?;
                std::fs::write(&cert_path, &id.cert_der).with_context(|| format!("writing {}", cert_path.display()))?;
                Ok(id)
            }
        }
    }

    pub fn fingerprint(&self) -> Fingerprint {
        Fingerprint::of(&self.cert_der)
    }
}

/// Writes a secret file readable only by the current user.
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path).with_context(|| format!("creating {}", path.display()))?;
    f.write_all(bytes).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_parsing() {
        let id = Identity::generate().unwrap();
        let fp = id.fingerprint();
        assert_eq!(parse_fingerprint(&fp.to_hex()).unwrap(), fp);
        let spaced: String = fp.to_hex().as_bytes().chunks(2).map(|c| std::str::from_utf8(c).unwrap()).collect::<Vec<_>>().join(":");
        assert_eq!(parse_fingerprint(&spaced).unwrap(), fp);
        assert!(parse_fingerprint("abcd").is_err());
        assert!(parse_fingerprint("zz").is_err());
    }

    #[test]
    fn identity_persists_and_key_is_private() {
        let dir = std::env::temp_dir().join(format!("opensky-id-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let a = Identity::load_or_generate(&dir).unwrap();
        let b = Identity::load_or_generate(&dir).unwrap();
        assert_eq!(a.fingerprint(), b.fingerprint(), "second load reuses the stored identity");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("host-key.der")).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        // A half-deleted identity is an error, not a silent re-key.
        std::fs::remove_file(dir.join("host-cert.der")).unwrap();
        assert!(Identity::load_or_generate(&dir).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
