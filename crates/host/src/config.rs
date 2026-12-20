//! Host state on disk: the TLS identity and the pairing token.

use anyhow::{bail, Context, Result};
use opensky_transport::PrivateDir;
use rand::RngCore;
use std::path::PathBuf;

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

fn parse_token(bytes: &[u8]) -> Result<String> {
    let token = std::str::from_utf8(bytes).ok().map(str::trim).unwrap_or("");
    if token.len() < 16 || !token.chars().all(|c| c.is_ascii_graphic()) {
        bail!("the stored pairing token ({TOKEN_FILE}) is malformed. Delete the file to generate a new one (clients must then re-pair).");
    }
    Ok(token.to_owned())
}

/// Loads the pairing token, creating one on first run.
pub fn load_or_create_token(dir: &PrivateDir) -> Result<String> {
    if let Some(bytes) = dir.read_secret(TOKEN_FILE)? {
        return parse_token(&bytes);
    }
    let token = new_token();
    if dir.install_secret(TOKEN_FILE, token.as_bytes())? {
        return Ok(token);
    }
    // Lost a race with another instance; use the token it wrote.
    let bytes = dir.read_secret(TOKEN_FILE)?.with_context(|| format!("{TOKEN_FILE} vanished while loading"))?;
    parse_token(&bytes)
}

/// Replaces the pairing token. Every client has to be given the new one.
pub fn reset_token(dir: &PrivateDir) -> Result<String> {
    dir.remove(TOKEN_FILE)?;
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
        let path = temp_dir("token");
        let dir = PrivateDir::open_or_create(&path).unwrap();
        let a = load_or_create_token(&dir).unwrap();
        assert_eq!(a.len(), 32);
        assert_eq!(load_or_create_token(&dir).unwrap(), a, "reused across runs");
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(path.join(TOKEN_FILE)).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let b = reset_token(&dir).unwrap();
        assert_ne!(a, b);
        assert_eq!(load_or_create_token(&dir).unwrap(), b);
        std::fs::remove_dir_all(&path).unwrap();
    }

    #[test]
    fn malformed_token_file_is_refused() {
        let path = temp_dir("token-bad");
        let dir = PrivateDir::open_or_create(&path).unwrap();
        load_or_create_token(&dir).unwrap();
        std::fs::write(path.join(TOKEN_FILE), "short").unwrap();
        assert!(load_or_create_token(&dir).is_err());
        std::fs::write(path.join(TOKEN_FILE), "contains spaces and is long enough").unwrap();
        assert!(load_or_create_token(&dir).is_err());
        std::fs::remove_dir_all(&path).unwrap();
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
