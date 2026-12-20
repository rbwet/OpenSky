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

/// Checks that `dir` is a directory only the current user controls: a real
/// directory (not a symlink), owned by us, and not writable by anyone else.
///
/// This is what makes the rest of the secret handling sound. If nobody else
/// can create, rename or replace entries in the directory, then the files in
/// it cannot be swapped out from under us between two operations.
pub fn ensure_private_dir(dir: &Path) -> Result<()> {
    let meta = std::fs::symlink_metadata(dir).with_context(|| format!("inspecting {}", dir.display()))?;
    if !meta.file_type().is_dir() {
        bail!("{} is not a directory (a symlink is not accepted for secret storage)", dir.display());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        // SAFETY: geteuid has no preconditions.
        let me = unsafe { libc::geteuid() };
        if meta.uid() != me {
            bail!("{} is owned by uid {}, not by the current user (uid {me})", dir.display(), meta.uid());
        }
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o022 != 0 {
            bail!(
                "{} is writable by other users (mode {:03o}); secrets cannot be stored safely there. Fix with `chmod go-w`.",
                dir.display(),
                mode
            );
        }
    }
    Ok(())
}

/// Creates `dir` (mode 0700) if needed and verifies it with [`ensure_private_dir`].
fn prepare_private_dir(dir: &Path) -> Result<()> {
    if std::fs::symlink_metadata(dir).is_err() {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    ensure_private_dir(dir)
}

/// Reads a secret file from a private directory.
///
/// The file is opened without following symlinks and every check (regular
/// file, owned by us, mode 0600) is made on the *opened descriptor*, which is
/// then the one that is read — so what was checked is what was read.
///
/// Returns `Ok(None)` if the file (or its directory) does not exist.
pub fn read_secret_file(path: &Path) -> Result<Option<Vec<u8>>> {
    use std::io::Read;
    let dir = path.parent().unwrap_or(Path::new("."));
    match std::fs::symlink_metadata(dir) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        _ => ensure_private_dir(dir)?,
    }

    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = match opts.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        // O_NOFOLLOW on a symlink fails with ELOOP.
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
            bail!("{} is a symlink; secrets are only read from regular files", path.display())
        }
        Err(e) => return Err(e).with_context(|| format!("opening {}", path.display())),
    };
    let meta = file.metadata().with_context(|| format!("inspecting {}", path.display()))?;
    if !meta.file_type().is_file() {
        bail!("{} is not a regular file", path.display());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let me = unsafe { libc::geteuid() };
        if meta.uid() != me {
            bail!("{} is owned by uid {}, not by the current user (uid {me})", path.display(), meta.uid());
        }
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
    if meta.len() > 1024 * 1024 {
        bail!("{} is implausibly large for a secret ({} bytes)", path.display(), meta.len());
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.read_to_end(&mut bytes).with_context(|| format!("reading {}", path.display()))?;
    if bytes.is_empty() {
        bail!("{} is empty; delete it to generate a new one", path.display());
    }
    Ok(Some(bytes))
}

/// Atomically installs a new secret file at `path` with mode 0600, in a
/// directory verified to be private.
///
/// Returns `Ok(false)` — leaving the existing file untouched — if something is
/// already there, including when another process won the race to create it.
pub fn install_secret_file(path: &Path, bytes: &[u8]) -> Result<bool> {
    let dir = path.parent().unwrap_or(Path::new("."));
    prepare_private_dir(dir)?;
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
        // No identity in the current format. Before minting a new one, look
        // for one in the older two-file layout: silently replacing it would
        // change the fingerprint every paired client has pinned.
        let fresh = match Self::load_legacy(dir)? {
            Some(legacy) => legacy,
            None => Self::generate()?,
        };
        if install_secret_file(&path, &fresh.encode())? {
            return Ok(fresh);
        }
        // Another process created it first; use theirs so both agree.
        let bytes = read_secret_file(&path)?.with_context(|| format!("{} vanished while loading", path.display()))?;
        Self::decode(&bytes).with_context(|| format!("host identity {} is corrupt", path.display()))
    }

    /// Reads an identity stored as `host-cert.der` + `host-key.der`.
    ///
    /// `Ok(None)` if neither file exists. A partial or invalid pair is an
    /// error: that is a damaged install, and the user has to decide whether to
    /// restore it or delete it and re-pair.
    fn load_legacy(dir: &Path) -> Result<Option<Self>> {
        let cert_path = dir.join(LEGACY_CERT);
        let key_path = dir.join(LEGACY_KEY);
        let exists = |p: &Path| std::fs::symlink_metadata(p).is_ok();
        match (exists(&cert_path), exists(&key_path)) {
            (false, false) => return Ok(None),
            (true, true) => {}
            _ => bail!(
                "found only one of {LEGACY_CERT} / {LEGACY_KEY} in {}. Restore the missing file, or delete the \
                 remaining one to generate a new identity (every client will then need to pair again).",
                dir.display()
            ),
        }
        // The key gets the full secret-file treatment. The certificate is
        // public; it only has to be a regular file in the (verified) directory.
        let key_der = read_secret_file(&key_path)?.with_context(|| format!("{} vanished", key_path.display()))?;
        let cert_meta = std::fs::symlink_metadata(&cert_path)?;
        if !cert_meta.file_type().is_file() {
            bail!("{} is not a regular file", cert_path.display());
        }
        let cert_der = std::fs::read(&cert_path).with_context(|| format!("reading {}", cert_path.display()))?;
        let id = Self { cert_der, key_der };
        id.validate().with_context(|| format!("legacy identity in {} is invalid", dir.display()))?;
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
        assert!(err.contains("is a symlink"), "{err}");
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

    /// Upgrading from the two-file layout must keep the fingerprint clients pinned.
    #[test]
    fn legacy_identity_is_migrated_not_replaced() {
        let dir = temp_dir("id-legacy");
        prepare_private_dir(&dir).unwrap();
        let old = Identity::generate().unwrap();
        std::fs::write(dir.join(LEGACY_CERT), &old.cert_der).unwrap();
        assert!(install_secret_file(&dir.join(LEGACY_KEY), &old.key_der).unwrap());

        let loaded = Identity::load_or_generate(&dir).unwrap();
        assert_eq!(loaded.fingerprint(), old.fingerprint(), "the existing identity is kept");
        assert!(dir.join(FILE_NAME).exists(), "and stored in the current format");
        // From now on the new file is authoritative, even if the legacy files go away.
        std::fs::remove_file(dir.join(LEGACY_CERT)).unwrap();
        std::fs::remove_file(dir.join(LEGACY_KEY)).unwrap();
        assert_eq!(Identity::load_or_generate(&dir).unwrap().fingerprint(), old.fingerprint());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn damaged_legacy_identity_is_an_error_not_a_rekey() {
        // Only one of the two files.
        let dir = temp_dir("id-legacy-half");
        prepare_private_dir(&dir).unwrap();
        let old = Identity::generate().unwrap();
        std::fs::write(dir.join(LEGACY_CERT), &old.cert_der).unwrap();
        let err = format!("{:#}", Identity::load_or_generate(&dir).err().unwrap());
        assert!(err.contains("found only one of"), "{err}");
        assert!(!dir.join(FILE_NAME).exists(), "nothing was generated");

        // Both present, but the key belongs to a different certificate.
        let other = Identity::generate().unwrap();
        assert!(install_secret_file(&dir.join(LEGACY_KEY), &other.key_der).unwrap());
        let err = format!("{:#}", Identity::load_or_generate(&dir).err().unwrap());
        assert!(err.contains("legacy identity") && err.contains("invalid"), "{err}");
        assert!(!dir.join(FILE_NAME).exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn untrusted_directories_are_refused() {
        use std::os::unix::fs::PermissionsExt;
        // A directory other users can write to: they could swap files in it.
        let dir = temp_dir("id-dir-open");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        let err = format!("{:#}", Identity::load_or_generate(&dir).err().unwrap());
        assert!(err.contains("writable by other users"), "{err}");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "nothing was written there");

        // An identity that exists is not read from such a directory either.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let id = Identity::load_or_generate(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o770)).unwrap();
        assert!(Identity::load_or_generate(&dir).is_err(), "group-writable");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(Identity::load_or_generate(&dir).unwrap().fingerprint(), id.fingerprint(), "readable-by-others is fine");

        // A symlink standing in for the state directory is not followed.
        let link = temp_dir("id-dir-link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        let err = format!("{:#}", Identity::load_or_generate(&link).err().unwrap());
        assert!(err.contains("not a directory"), "{err}");
        assert!(read_secret_file(&link.join(FILE_NAME)).is_err());
        assert!(install_secret_file(&link.join("x"), b"y").is_err());
        std::fs::remove_file(&link).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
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
