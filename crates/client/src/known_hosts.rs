//! Remembered host fingerprints (trust on first use), one `address fingerprint`
//! pair per line. Fingerprints are public, so this file needs no secrecy — but
//! it is what stops a later impostor, so writes are atomic.

use anyhow::{Context, Result};
use opensky_transport::{parse_fingerprint, Fingerprint};
use std::path::{Path, PathBuf};

pub struct KnownHosts {
    path: PathBuf,
    entries: Vec<(String, Fingerprint)>,
}

impl KnownHosts {
    /// Default location: `<data dir>/OpenSky/client/known_hosts`.
    pub fn default_path() -> Result<PathBuf> {
        Ok(dirs::data_dir().context("cannot locate the user data directory")?.join("OpenSky").join("client").join("known_hosts"))
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let mut entries = Vec::new();
        for (n, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (host, fp) = line
                .split_once(char::is_whitespace)
                .with_context(|| format!("{}:{}: expected `address fingerprint`", path.display(), n + 1))?;
            let fp = parse_fingerprint(fp.trim()).with_context(|| format!("{}:{}", path.display(), n + 1))?;
            entries.push((host.to_owned(), fp));
        }
        Ok(Self { path: path.to_owned(), entries })
    }

    pub fn get(&self, host: &str) -> Option<Fingerprint> {
        self.entries.iter().find(|(h, _)| h == host).map(|(_, fp)| *fp)
    }

    /// Records `host`'s fingerprint, replacing any previous one, and saves.
    pub fn remember(&mut self, host: &str, fingerprint: Fingerprint) -> Result<()> {
        self.entries.retain(|(h, _)| h != host);
        self.entries.push((host.to_owned(), fingerprint));
        self.save()
    }

    fn save(&self) -> Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let mut text = String::from("# OpenSky known hosts: address fingerprint(sha256 of the host certificate)\n");
        for (host, fp) in &self.entries {
            text.push_str(&format!("{host} {fp}\n"));
        }
        // Write-then-rename so a crash never leaves a truncated file (which
        // would silently drop pins).
        let tmp = self.path.with_extension(format!("tmp{}", std::process::id()));
        std::fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::rename(&tmp, &self.path).with_context(|| format!("replacing {}", self.path.display()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remember_and_reload() {
        let dir = std::env::temp_dir().join(format!("opensky-kh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("nested").join("known_hosts");
        let mut kh = KnownHosts::load(&path).unwrap();
        assert_eq!(kh.get("mac.local:47800"), None);

        let a = Fingerprint([0xAB; 32]);
        let b = Fingerprint([0xCD; 32]);
        kh.remember("mac.local:47800", a).unwrap();
        kh.remember("10.0.0.5:47800", b).unwrap();
        let kh = KnownHosts::load(&path).unwrap();
        assert_eq!(kh.get("mac.local:47800"), Some(a));
        assert_eq!(kh.get("10.0.0.5:47800"), Some(b));
        assert_eq!(kh.get("mac.local:1"), None, "the port is part of the identity");

        // Re-pairing replaces the old pin rather than adding a second line.
        let mut kh = kh;
        kh.remember("mac.local:47800", b).unwrap();
        let kh = KnownHosts::load(&path).unwrap();
        assert_eq!(kh.get("mac.local:47800"), Some(b));
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().filter(|l| l.starts_with("mac.local")).count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn corrupt_file_is_an_error_not_an_empty_list() {
        let dir = std::env::temp_dir().join(format!("opensky-kh-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("known_hosts");
        std::fs::write(&path, "mac.local:47800 not-a-fingerprint\n").unwrap();
        assert!(KnownHosts::load(&path).is_err(), "silently ignoring it would discard a pin");
        std::fs::write(&path, "# comment\n\nmac.local:47800\n").unwrap();
        assert!(KnownHosts::load(&path).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
