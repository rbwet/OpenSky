//! The host's long-lived TLS identity: a self-signed certificate + private key,
//! identified to clients by the SHA-256 fingerprint of the certificate.
//!
//! Clients pin that fingerprint, so the identity must never change behind the
//! user's back. Loading is therefore strict: a new identity is generated only
//! when none exists at all; anything unreadable, empty, malformed, mismatched
//! or too widely readable is an error for a human to resolve.

use anyhow::{bail, Context, Result};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use std::fmt;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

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

/// Reads a secret file, refusing anything that is not a regular file readable
/// only by its owner (so a symlink, or a key some other user can read, is an
/// error rather than something we quietly trust).
///
/// Returns `Ok(None)` if the file does not exist.
pub fn read_secret_file(path: &Path) -> Result<Option<Vec<u8>>> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("inspecting {}", path.display())),
    };
    if !meta.file_type().is_file() {
        bail!("{} is not a regular file (symlinks are not followed for secrets)", path.display());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            bail!(
                "{} is accessible to other users (mode {:03o}); it must be 0600. \
                 Fix with `chmod 600` if you trust its contents, or delete it to generate a new one.",
                path.display(),
                mode
            );
        }
    }
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    if bytes.is_empty() {
        bail!("{} is empty; delete it to generate a new one", path.display());
    }
    Ok(Some(bytes))
}

/// Atomically installs a new secret file at `path` with mode 0600.
///
/// Returns `Ok(false)` — leaving the existing file untouched — if something is
/// already there, including when another process won the race to create it.
pub fn install_secret_file(path: &Path, bytes: &[u8]) -> Result<bool> {
    let dir = path.parent().unwrap_or(Path::new("."));
    create_private_dir(dir)?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("secret");
    let nonce = ring::digest::digest(
        &ring::digest::SHA256,
        format!("{:?}{}{:?}", std::time::SystemTime::now(), std::process::id(), std::thread::current().id()).as_bytes(),
    );
    let tmp: PathBuf = dir.join(format!(".{name}.{}.tmp", hex::encode(&nonce.as_ref()[..8])));

    let mut opts = std::fs::OpenOptions::new();
    // create_new = O_EXCL: never follows a symlink, never reuses an existing
    // file (whose permissions `mode` would not have applied to).
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let write = || -> Result<()> {
        let mut f = opts.open(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    };
    if let Err(e) = write() {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    // A hard link is an atomic "create if absent": it fails if `path` exists.
    let linked = std::fs::hard_link(&tmp, path);
    let _ = std::fs::remove_file(&tmp);
    match linked {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e).with_context(|| format!("installing {}", path.display())),
    }
}

fn create_private_dir(dir: &Path) -> Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir).with_context(|| format!("creating {}", dir.display()))
}

const MAGIC: &[u8; 8] = b"OSKYID1\n";
const FILE_NAME: &str = "host-identity.bin";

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
    pub fn load_or_generate(dir: &Path) -> Result<Self> {
        let path = dir.join(FILE_NAME);
        if let Some(bytes) = read_secret_file(&path)? {
            return Self::decode(&bytes).with_context(|| {
                format!(
                    "host identity {} is corrupt. Delete it to generate a new identity \
                     (every client will then need to pair again).",
                    path.display()
                )
            });
        }
        let fresh = Self::generate()?;
        if install_secret_file(&path, &fresh.encode())? {
            return Ok(fresh);
        }
        // Another process created it first; use theirs so both agree.
        let bytes = read_secret_file(&path)?.with_context(|| format!("{} vanished while loading", path.display()))?;
        Self::decode(&bytes).with_context(|| format!("host identity {} is corrupt", path.display()))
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

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("opensky-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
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
        let a = Identity::load_or_generate(&dir).unwrap();
        let b = Identity::load_or_generate(&dir).unwrap();
        assert_eq!(a.fingerprint(), b.fingerprint(), "second load reuses the stored identity");
        assert_eq!(a.key_der, b.key_der);
        #[cfg(unix)]
        {
            assert_eq!(mode(&dir.join(FILE_NAME)), 0o600);
            assert_eq!(mode(&dir), 0o700);
        }
        let leftovers: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(leftovers.len(), 1, "no temp files left behind: {leftovers:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn damaged_identities_are_errors_not_silent_rekeys() {
        let dir = temp_dir("id-damaged");
        let original = Identity::load_or_generate(&dir).unwrap();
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
            let result = Identity::load_or_generate(&dir);
            assert!(result.is_err(), "{name}: must be refused");
            assert_eq!(std::fs::read(&path).unwrap(), bytes, "{name}: the file must be left exactly as found");
        }

        std::fs::write(&path, &good).unwrap();
        assert_eq!(Identity::load_or_generate(&dir).unwrap().fingerprint(), original.fingerprint());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn permissive_or_symlinked_identity_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("id-perms");
        Identity::load_or_generate(&dir).unwrap();
        let path = dir.join(FILE_NAME);

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = format!("{:#}", Identity::load_or_generate(&dir).err().unwrap());
        assert!(err.contains("accessible to other users"), "{err}");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(Identity::load_or_generate(&dir).is_ok());

        // A symlink in place of the identity is not followed.
        let real = dir.join("elsewhere.bin");
        std::fs::rename(&path, &real).unwrap();
        std::os::unix::fs::symlink(&real, &path).unwrap();
        let err = format!("{:#}", Identity::load_or_generate(&dir).err().unwrap());
        assert!(err.contains("not a regular file"), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn install_never_overwrites_and_never_inherits_loose_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("id-install");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("token");

        // A pre-existing world-readable file must not receive the secret.
        std::fs::write(&path, b"").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(!install_secret_file(&path, b"secret").unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), b"", "existing file untouched");

        std::fs::remove_file(&path).unwrap();
        assert!(install_secret_file(&path, b"secret").unwrap());
        assert_eq!(mode(&path), 0o600);
        assert!(!install_secret_file(&path, b"other").unwrap());
        assert_eq!(read_secret_file(&path).unwrap().unwrap(), b"secret");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn concurrent_first_use_agrees_on_one_identity() {
        let dir = temp_dir("id-race");
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let dir = dir.clone();
                std::thread::spawn(move || Identity::load_or_generate(&dir).unwrap().fingerprint())
            })
            .collect();
        let prints: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert!(prints.windows(2).all(|w| w[0] == w[1]), "every racer must end up with the same identity");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
