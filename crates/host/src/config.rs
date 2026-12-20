//! Host state on disk: the TLS identity and the pairing token.

use anyhow::{bail, Context, Result};
use opensky_transport::{install_secret_file, read_secret_file};
use rand::RngCore;
use std::path::{Path, PathBuf};

const TOKEN_FILE: &str = "pairing-token";

/// `~/Library/Application Support/OpenSky/host`, unless overridden.
pub fn state_dir(overridden: Option<PathBuf>) -> Result<PathBuf> {
    match overridden {
        Some(p) => Ok(p),
        None => Ok(dirs::data_dir().context("cannot locate the user's Application Support directory")?.join("OpenSky").join("host")),
    }
}

fn new_token() -> String {
    // 128 bits from the OS CSPRNG: not guessable, so no lockout logic is needed.
    let mut bytes = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

fn parse_token(bytes: &[u8], path: &Path) -> Result<String> {
    let token = std::str::from_utf8(bytes).ok().map(str::trim).unwrap_or("");
    if token.len() < 16 || !token.chars().all(|c| c.is_ascii_graphic()) {
        bail!(
            "pairing token in {} is malformed. Delete the file to generate a new one (clients must then re-pair).",
            path.display()
        );
    }
    Ok(token.to_owned())
}

/// Loads the pairing token, creating one on first run.
pub fn load_or_create_token(dir: &Path) -> Result<String> {
    let path = dir.join(TOKEN_FILE);
    if let Some(bytes) = read_secret_file(&path)? {
        return parse_token(&bytes, &path);
    }
    let token = new_token();
    if install_secret_file(&path, token.as_bytes())? {
        return Ok(token);
    }
    // Lost a race with another instance; use the token it wrote.
    let bytes = read_secret_file(&path)?.with_context(|| format!("{} vanished while loading", path.display()))?;
    parse_token(&bytes, &path)
}

/// Replaces the pairing token. Every client has to be given the new one.
pub fn reset_token(dir: &Path) -> Result<String> {
    let path = dir.join(TOKEN_FILE);
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("removing {}", path.display())),
    }
    load_or_create_token(dir)
}

/// Constant-time comparison, so response timing reveals nothing about the
/// token's contents. (Its length is not secret: tokens are always 32 hex digits.)
pub fn token_matches(presented: &str, expected: &str) -> bool {
    use subtle::ConstantTimeEq;
    presented.as_bytes().ct_eq(expected.as_bytes()).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("opensky-host-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn token_is_stable_private_and_resettable() {
        let dir = temp_dir("token");
        let a = load_or_create_token(&dir).unwrap();
        assert_eq!(a.len(), 32);
        assert_eq!(load_or_create_token(&dir).unwrap(), a, "reused across runs");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join(TOKEN_FILE)).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let b = reset_token(&dir).unwrap();
        assert_ne!(a, b);
        assert_eq!(load_or_create_token(&dir).unwrap(), b);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn malformed_token_file_is_refused() {
        let dir = temp_dir("token-bad");
        load_or_create_token(&dir).unwrap();
        std::fs::write(dir.join(TOKEN_FILE), "short").unwrap();
        assert!(load_or_create_token(&dir).is_err());
        std::fs::write(dir.join(TOKEN_FILE), "contains spaces and is long enough").unwrap();
        assert!(load_or_create_token(&dir).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn token_comparison() {
        let t = new_token();
        assert!(token_matches(&t, &t));
        assert!(!token_matches("", &t));
        assert!(!token_matches(&t[..31], &t));
        assert!(!token_matches(&format!("{t}0"), &t));
        let mut flipped = t.clone().into_bytes();
        flipped[5] ^= 1;
        assert!(!token_matches(std::str::from_utf8(&flipped).unwrap(), &t));
        assert_ne!(new_token(), new_token());
    }
}
