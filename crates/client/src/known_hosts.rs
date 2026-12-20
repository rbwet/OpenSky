//! Remembered host fingerprints (trust on first use), one `address fingerprint`
//! pair per line. Fingerprints are public, so this file needs no secrecy — but
//! it is what stops a later impostor, so updates are locked, merged and atomic.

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
    ///
    /// Safe against another client doing the same at the same moment: the file
    /// is locked, re-read and merged before being rewritten, so neither
    /// process's new pin overwrites the other's.
    pub fn remember(&mut self, host: &str, fingerprint: Fingerprint) -> Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let _lock = FileLock::acquire(&self.path.with_extension("lock"))?;
        // What is on disk now may be newer than what we loaded.
        self.entries = Self::load(&self.path)?.entries;
        self.entries.retain(|(h, _)| h != host);
        self.entries.push((host.to_owned(), fingerprint));
        self.save()
    }

    fn save(&self) -> Result<()> {
        use std::io::Write;
        let mut text = String::from("# OpenSky known hosts: address fingerprint(sha256 of the host certificate)\n");
        for (host, fp) in &self.entries {
            text.push_str(&format!("{host} {fp}\n"));
        }
        // Write a private temporary file and rename it into place, so a crash
        // never leaves a truncated file (which would silently drop pins).
        // `create_new` refuses to follow a symlink or reuse an existing file.
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
        let tmp = self.path.with_extension(format!("tmp-{}-{nonce}", std::process::id()));
        // Creation comes first and on its own: if it fails (say the name is
        // taken) there is nothing of ours to clean up, and we must not remove
        // whatever is already there.
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        // From here on the temporary file is ours to remove on failure.
        let written = f.write_all(text.as_bytes()).and_then(|()| f.sync_all());
        drop(f);
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(e).with_context(|| format!("writing {}", tmp.display()));
        }
        std::fs::rename(&tmp, &self.path).with_context(|| format!("replacing {}", self.path.display())).inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
    }
}

/// An exclusive advisory lock, released when dropped.
struct FileLock(#[allow(dead_code)] std::fs::File);

impl FileLock {
    fn acquire(path: &Path) -> Result<Self> {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .with_context(|| format!("opening lock file {}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            extern "C" {
                fn flock(fd: std::ffi::c_int, operation: std::ffi::c_int) -> std::ffi::c_int;
            }
            const LOCK_EX: std::ffi::c_int = 2;
            // SAFETY: valid descriptor; blocks until the lock is ours. The lock
            // is released by the kernel when the file is closed.
            if unsafe { flock(file.as_raw_fd(), LOCK_EX) } != 0 {
                return Err(std::io::Error::last_os_error()).with_context(|| format!("locking {}", path.display()));
            }
        }
        Ok(Self(file))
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

    /// Two clients pairing with different hosts at the same moment: neither
    /// pin may be lost to the other's write.
    #[test]
    fn concurrent_updates_are_merged_not_overwritten() {
        let dir = std::env::temp_dir().join(format!("opensky-kh-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("known_hosts");
        // Every writer loads the (empty) file first, as two processes would.
        let mut writers: Vec<KnownHosts> = (0..16).map(|_| KnownHosts::load(&path).unwrap()).collect();
        let handles: Vec<_> = writers
            .drain(..)
            .enumerate()
            .map(|(i, mut kh)| std::thread::spawn(move || kh.remember(&format!("host{i}:47800"), Fingerprint([i as u8; 32])).unwrap()))
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let kh = KnownHosts::load(&path).unwrap();
        for i in 0..16 {
            assert_eq!(kh.get(&format!("host{i}:47800")), Some(Fingerprint([i as u8; 32])), "host{i} was lost");
        }
        let leftovers: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).filter(|n| n.contains("tmp")).collect();
        assert!(leftovers.is_empty(), "temporary files left behind: {leftovers:?}");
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
