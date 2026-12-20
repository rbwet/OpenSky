//! The host's long-lived TLS identity: a self-signed certificate + private key,
//! identified to clients by the SHA-256 fingerprint of the certificate.
//!
//! Clients pin that fingerprint, so the identity must never change behind the
//! user's back. Loading is therefore strict: a new identity is generated only
//! when none exists at all; anything unreadable, empty, malformed, mismatched
//! or too widely readable is an error for a human to resolve.

#[cfg(unix)]
use crate::secret::PrivateDir;
use anyhow::{bail, Context, Result};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use std::fmt;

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
    let arr: [u8; 32] =
        bytes.try_into().map_err(|b: Vec<u8>| anyhow::anyhow!("fingerprint must be 32 bytes, got {}", b.len()))?;
    Ok(Fingerprint(arr))
}

const MAGIC: &[u8; 8] = b"OSKYID1\n";
const FILE_NAME: &str = "host-identity.bin";
/// Layout used before the single-file format: certificate and key side by side.
const LEGACY_CERT: &str = "host-cert.der";
const LEGACY_KEY: &str = "host-key.der";

#[derive(Clone)]
pub struct Identity {
    pub cert_der: Vec<u8>,
    /// PKCS#8 private key.
    pub key_der: Vec<u8>,
}

impl Identity {
    pub fn generate() -> Result<Self> {
        let ck = rcgen::generate_simple_self_signed(vec!["opensky".to_string()]).context("generating host certificate")?;
        let id = Self { cert_der: ck.cert.der().to_vec(), key_der: ck.key_pair.serialize_der() };
        id.validate()?;
        Ok(id)
    }

    /// Loads the identity stored in `dir`, generating one only if none exists.
    #[cfg(unix)]
    pub fn load_or_generate(dir: &PrivateDir) -> Result<Self> {
        if let Some(bytes) = dir.read_secret(FILE_NAME)? {
            return Self::decode(&bytes).with_context(|| {
                format!(
                    "host identity file {FILE_NAME} is corrupt. Delete it to generate a new identity \
                     (every client will then need to pair again)."
                )
            });
        }
        // No identity in the current format. Before minting a new one, look
        // for one in the older two-file layout: silently replacing it would
        // change the fingerprint every paired client has pinned.
        let fresh = match Self::load_legacy(dir)? {
            Some(legacy) => legacy,
            None => Self::generate()?,
        };
        if dir.install_secret(FILE_NAME, &fresh.encode())? {
            return Ok(fresh);
        }
        // Another process created it first; use theirs so both agree.
        let bytes = dir.read_secret(FILE_NAME)?.with_context(|| format!("{FILE_NAME} vanished while loading"))?;
        Self::decode(&bytes).with_context(|| format!("host identity file {FILE_NAME} is corrupt"))
    }

    /// Reads an identity stored as `host-cert.der` + `host-key.der`.
    ///
    /// `Ok(None)` only if both are definitely absent. A partial or invalid
    /// pair — or any failure to even look — is an error: that is a damaged
    /// install, and the user has to decide whether to restore it or delete it
    /// and re-pair. Generating a new identity is never the fallback.
    #[cfg(unix)]
    fn load_legacy(dir: &PrivateDir) -> Result<Option<Self>> {
        match (dir.exists(LEGACY_CERT)?, dir.exists(LEGACY_KEY)?) {
            (false, false) => return Ok(None),
            (true, true) => {}
            _ => bail!(
                "found only one of {LEGACY_CERT} / {LEGACY_KEY}. Restore the missing file, or delete the \
                 remaining one to generate a new identity (every client will then need to pair again)."
            ),
        }
        // The key gets the full secret-file treatment. The certificate is
        // public; it only has to be a regular file.
        let key_der = dir.read_secret(LEGACY_KEY)?.with_context(|| format!("{LEGACY_KEY} vanished"))?;
        let cert_der = dir.read_public(LEGACY_CERT)?.with_context(|| format!("{LEGACY_CERT} vanished"))?;
        let id = Self { cert_der, key_der };
        id.validate().context("legacy identity (host-cert.der / host-key.der) is invalid")?;
        Ok(Some(id))
    }

    pub fn fingerprint(&self) -> Fingerprint {
        Fingerprint::of(&self.cert_der)
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(MAGIC.len() + 4 + self.cert_der.len() + self.key_der.len());
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&(self.cert_der.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.cert_der);
        out.extend_from_slice(&self.key_der);
        out
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        let rest = bytes.strip_prefix(MAGIC.as_slice()).context("not an OpenSky identity file")?;
        if rest.len() < 4 {
            bail!("truncated identity file");
        }
        let cert_len = u32::from_le_bytes(rest[..4].try_into().unwrap()) as usize;
        let rest = &rest[4..];
        if cert_len == 0 || cert_len >= rest.len() {
            bail!("truncated identity file");
        }
        let id = Self { cert_der: rest[..cert_len].to_vec(), key_der: rest[cert_len..].to_vec() };
        id.validate()?;
        Ok(id)
    }

    /// Checks that the key parses and actually belongs to the certificate.
    fn validate(&self) -> Result<()> {
        let provider = crate::tls::provider();
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key_der.clone()));
        let signing_key = provider.key_provider.load_private_key(key).context("private key is not usable")?;
        let certified = rustls::sign::CertifiedKey::new(vec![CertificateDer::from(self.cert_der.clone())], signing_key);
        certified.keys_match().context("private key does not match the certificate")?;
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("opensky-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn load(dir: &Path) -> Result<Identity> {
        Identity::load_or_generate(&PrivateDir::open_or_create(dir)?)
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn fingerprint_parsing() {
        let id = Identity::generate().unwrap();
        let fp = id.fingerprint();
        assert_eq!(parse_fingerprint(&fp.to_hex()).unwrap(), fp);
        let spaced: String =
            fp.to_hex().as_bytes().chunks(2).map(|c| std::str::from_utf8(c).unwrap()).collect::<Vec<_>>().join(":");
        assert_eq!(parse_fingerprint(&spaced).unwrap(), fp);
        assert!(parse_fingerprint("abcd").is_err());
        assert!(parse_fingerprint("zz").is_err());
    }

    #[test]
    fn identity_persists_privately() {
        let dir = temp_dir("id-persist");
        let a = load(&dir).unwrap();
        let b = load(&dir).unwrap();
        assert_eq!(a.fingerprint(), b.fingerprint(), "second load reuses the stored identity");
        assert_eq!(a.key_der, b.key_der);
        assert_eq!(mode(&dir.join(FILE_NAME)), 0o600);
        assert_eq!(mode(&dir), 0o700);
        let leftovers: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(leftovers.len(), 1, "no temp files left behind: {leftovers:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn damaged_identities_are_errors_not_silent_rekeys() {
        let dir = temp_dir("id-damaged");
        let original = load(&dir).unwrap();
        let path = dir.join(FILE_NAME);
        let good = std::fs::read(&path).unwrap();

        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("empty", vec![]),
            ("garbage", b"not an identity".to_vec()),
            ("truncated", good[..good.len() / 2].to_vec()),
            ("bad magic", {
                let mut b = good.clone();
                b[0] ^= 0xFF;
                b
            }),
            ("key from another identity", {
                let other = Identity::generate().unwrap();
                Identity { cert_der: original.cert_der.clone(), key_der: other.key_der }.encode()
            }),
        ];
        for (name, bytes) in cases {
            std::fs::write(&path, &bytes).unwrap();
            assert!(load(&dir).is_err(), "{name}: must be refused");
            assert_eq!(std::fs::read(&path).unwrap(), bytes, "{name}: the file must be left exactly as found");
        }

        std::fs::write(&path, &good).unwrap();
        assert_eq!(load(&dir).unwrap().fingerprint(), original.fingerprint());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn permissive_or_symlinked_identity_is_refused() {
        let dir = temp_dir("id-perms");
        load(&dir).unwrap();
        let path = dir.join(FILE_NAME);

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = format!("{:#}", load(&dir).err().unwrap());
        assert!(err.contains("accessible to other users"), "{err}");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(load(&dir).is_ok());

        // A symlink in place of the identity is not followed.
        let real = dir.join("elsewhere.bin");
        std::fs::rename(&path, &real).unwrap();
        std::os::unix::fs::symlink(&real, &path).unwrap();
        let err = format!("{:#}", load(&dir).err().unwrap());
        assert!(err.contains("is a symlink"), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Upgrading from the two-file layout must keep the fingerprint clients pinned.
    #[test]
    fn legacy_identity_is_migrated_not_replaced() {
        let path = temp_dir("id-legacy");
        let dir = PrivateDir::open_or_create(&path).unwrap();
        let old = Identity::generate().unwrap();
        std::fs::write(path.join(LEGACY_CERT), &old.cert_der).unwrap();
        assert!(dir.install_secret(LEGACY_KEY, &old.key_der).unwrap());

        let loaded = Identity::load_or_generate(&dir).unwrap();
        assert_eq!(loaded.fingerprint(), old.fingerprint(), "the existing identity is kept");
        assert!(path.join(FILE_NAME).exists(), "and stored in the current format");
        // From now on the new file is authoritative, even if the legacy files go away.
        std::fs::remove_file(path.join(LEGACY_CERT)).unwrap();
        std::fs::remove_file(path.join(LEGACY_KEY)).unwrap();
        assert_eq!(Identity::load_or_generate(&dir).unwrap().fingerprint(), old.fingerprint());
        std::fs::remove_dir_all(&path).unwrap();
    }

    #[test]
    fn damaged_legacy_identity_is_an_error_not_a_rekey() {
        // Only one of the two files.
        let path = temp_dir("id-legacy-half");
        let dir = PrivateDir::open_or_create(&path).unwrap();
        let old = Identity::generate().unwrap();
        std::fs::write(path.join(LEGACY_CERT), &old.cert_der).unwrap();
        let err = format!("{:#}", Identity::load_or_generate(&dir).err().unwrap());
        assert!(err.contains("found only one of"), "{err}");
        assert!(!path.join(FILE_NAME).exists(), "nothing was generated");

        // Both present, but the key belongs to a different certificate.
        let other = Identity::generate().unwrap();
        assert!(dir.install_secret(LEGACY_KEY, &other.key_der).unwrap());
        let err = format!("{:#}", Identity::load_or_generate(&dir).err().unwrap());
        assert!(err.contains("legacy identity") && err.contains("invalid"), "{err}");
        assert!(!path.join(FILE_NAME).exists());

        // A legacy key that cannot be trusted (readable by others) is an
        // error too — never a reason to quietly generate a replacement.
        std::fs::remove_file(path.join(LEGACY_KEY)).unwrap();
        assert!(dir.install_secret(LEGACY_KEY, &old.key_der).unwrap());
        std::fs::set_permissions(path.join(LEGACY_KEY), std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(Identity::load_or_generate(&dir).is_err());
        assert!(!path.join(FILE_NAME).exists());
        std::fs::remove_dir_all(&path).unwrap();
    }

    #[test]
    fn concurrent_first_use_agrees_on_one_identity() {
        // The directory does not exist yet: the racers also create it concurrently.
        let dir = temp_dir("id-race");
        assert!(!dir.exists());
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let dir = dir.clone();
                std::thread::spawn(move || load(&dir).unwrap().fingerprint())
            })
            .collect();
        let prints: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert!(prints.windows(2).all(|w| w[0] == w[1]), "every racer must end up with the same identity");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
