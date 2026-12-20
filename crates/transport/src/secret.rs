//! Storage for secrets (the host's private key, the pairing token).
//!
//! Everything goes through a [`PrivateDir`]: a directory that is opened once,
//! verified through its descriptor, and then used only via that descriptor
//! (`openat` / `linkat` / `unlinkat`). That gives three properties:
//!
//! * **Anchored.** After verification, nothing can redirect us elsewhere by
//!   renaming or replacing the directory's path or any ancestor of it — the
//!   descriptor still refers to the directory that was checked.
//! * **Private.** The directory must be owned by the current user and not
//!   writable by anyone else, by mode bits *or* by ACL (macOS grants access
//!   through ACLs independently of mode bits, and new files inherit them).
//!   Nobody else can therefore create, swap or remove entries in it.
//! * **Checked at the descriptor.** A secret file is opened without following
//!   symlinks, and its type, owner, mode and ACL are checked on the opened
//!   descriptor — the same one that is then read or written.
#![cfg(unix)]

use anyhow::{anyhow, bail, Context, Result};
use std::ffi::CString;
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Largest secret we will read; anything bigger is not one of ours.
const MAX_SECRET_BYTES: u64 = 1024 * 1024;

fn last_os_error() -> std::io::Error {
    std::io::Error::last_os_error()
}

fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// True if the open file has a non-empty extended ACL.
#[cfg(target_os = "macos")]
fn has_extended_acl(fd: RawFd) -> std::io::Result<bool> {
    use std::ffi::{c_int, c_void};
    extern "C" {
        fn acl_get_fd_np(fd: c_int, acl_type: c_int) -> *mut c_void;
        fn acl_get_entry(acl: *mut c_void, entry_id: c_int, entry_p: *mut *mut c_void) -> c_int;
        fn acl_free(obj: *mut c_void) -> c_int;
    }
    const ACL_TYPE_EXTENDED: c_int = 0x0000_0100;
    const ACL_FIRST_ENTRY: c_int = 0;
    // SAFETY: `fd` is a valid open descriptor; the ACL is freed below.
    unsafe {
        let acl = acl_get_fd_np(fd, ACL_TYPE_EXTENDED);
        if acl.is_null() {
            let err = last_os_error();
            // No ACL at all is reported as ENOENT.
            return if err.raw_os_error() == Some(libc::ENOENT) { Ok(false) } else { Err(err) };
        }
        let mut entry: *mut c_void = std::ptr::null_mut();
        let has_entry = acl_get_entry(acl, ACL_FIRST_ENTRY, &mut entry) == 0;
        acl_free(acl);
        Ok(has_entry)
    }
}

#[cfg(not(target_os = "macos"))]
fn has_extended_acl(_fd: RawFd) -> std::io::Result<bool> {
    Ok(false)
}

fn component(name: &str) -> Result<CString> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        bail!("{name:?} is not a plain file name");
    }
    CString::new(name).map_err(|_| anyhow!("{name:?} contains a NUL byte"))
}

/// A verified, descriptor-anchored directory for secrets.
pub struct PrivateDir {
    fd: OwnedFd,
    /// For messages only; never used to reach the directory again.
    display: PathBuf,
}

impl PrivateDir {
    /// Opens and verifies an existing directory. `Ok(None)` if it does not exist.
    pub fn open(path: &Path) -> Result<Option<Self>> {
        let c_path = CString::new(path.as_os_str().as_bytes()).map_err(|_| anyhow!("path contains a NUL byte"))?;
        // O_NOFOLLOW: the directory itself must not be a symlink.
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: valid NUL-terminated path; the returned fd is owned below.
        let raw = unsafe { libc::open(c_path.as_ptr(), flags) };
        if raw < 0 {
            let err = last_os_error();
            return match err.raw_os_error() {
                Some(libc::ENOENT) => Ok(None),
                Some(libc::ELOOP) | Some(libc::ENOTDIR) => {
                    bail!("{} is not a directory (a symlink is not accepted for secret storage)", path.display())
                }
                _ => Err(err).with_context(|| format!("opening {}", path.display())),
            };
        }
        // SAFETY: `raw` is a freshly opened descriptor we own.
        let dir = Self { fd: unsafe { OwnedFd::from_raw_fd(raw) }, display: path.to_owned() };
        dir.verify()?;
        Ok(Some(dir))
    }

    /// Opens the directory, creating it (mode 0700, with any missing parents)
    /// first if necessary. The result is verified either way.
    pub fn open_or_create(path: &Path) -> Result<Self> {
        if let Some(dir) = Self::open(path)? {
            return Ok(dir);
        }
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(path).with_context(|| format!("creating {}", path.display()))?;
        // Whatever now sits at `path` is opened and verified like any other
        // directory; if someone swapped it in the meantime, verification fails.
        Self::open(path)?.with_context(|| format!("{} vanished right after it was created", path.display()))
    }

    /// The checks that make the directory trustworthy, on the open descriptor.
    fn verify(&self) -> Result<()> {
        let file = self.as_file()?;
        let meta = file.metadata().with_context(|| format!("inspecting {}", self.display.display()))?;
        if !meta.is_dir() {
            bail!("{} is not a directory", self.display.display());
        }
        if meta.uid() != euid() {
            bail!("{} is owned by uid {}, not by the current user (uid {})", self.display.display(), meta.uid(), euid());
        }
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o022 != 0 {
            bail!(
                "{} is writable by other users (mode {mode:03o}); secrets cannot be stored safely there. Fix with `chmod go-w`.",
                self.display.display()
            );
        }
        if has_extended_acl(self.fd.as_raw_fd()).with_context(|| format!("reading the ACL of {}", self.display.display()))? {
            bail!(
                "{} has an access control list; ACLs can grant other users access regardless of its mode, and files \
                 created inside inherit them. Remove it with `chmod -N`.",
                self.display.display()
            );
        }
        Ok(())
    }

    /// A `File` view of the directory descriptor (for `fstat`), without taking ownership.
    fn as_file(&self) -> Result<File> {
        Ok(File::from(self.fd.try_clone().context("duplicating directory descriptor")?))
    }

    fn describe(&self, name: &str) -> String {
        self.display.join(name).display().to_string()
    }

    /// Whether an entry called `name` exists (without following a symlink).
    /// Only "not found" counts as absent; any other failure is an error.
    pub fn exists(&self, name: &str) -> Result<bool> {
        let c_name = component(name)?;
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: valid dirfd, NUL-terminated name, and a stat buffer to fill.
        let rc = unsafe { libc::fstatat(self.fd.as_raw_fd(), c_name.as_ptr(), st.as_mut_ptr(), libc::AT_SYMLINK_NOFOLLOW) };
        if rc == 0 {
            return Ok(true);
        }
        let err = last_os_error();
        if err.raw_os_error() == Some(libc::ENOENT) {
            Ok(false)
        } else {
            Err(err).with_context(|| format!("inspecting {}", self.describe(name)))
        }
    }

    /// Opens `name` for reading without following symlinks. `Ok(None)` if absent.
    fn open_entry(&self, name: &str) -> Result<Option<File>> {
        let c_name = component(name)?;
        // O_NONBLOCK so a FIFO planted under this name cannot hang us; the
        // regular-file check that follows rejects it.
        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
        // SAFETY: valid dirfd and NUL-terminated name.
        let raw = unsafe { libc::openat(self.fd.as_raw_fd(), c_name.as_ptr(), flags) };
        if raw < 0 {
            let err = last_os_error();
            return match err.raw_os_error() {
                Some(libc::ENOENT) => Ok(None),
                Some(libc::ELOOP) => bail!("{} is a symlink; only regular files are read", self.describe(name)),
                _ => Err(err).with_context(|| format!("opening {}", self.describe(name))),
            };
        }
        // SAFETY: `raw` is a freshly opened descriptor we own.
        Ok(Some(unsafe { File::from_raw_fd(raw) }))
    }

    /// Checks made on an opened secret before a single byte is read or written.
    fn verify_secret(&self, file: &File, name: &str) -> Result<u64> {
        let meta = file.metadata().with_context(|| format!("inspecting {}", self.describe(name)))?;
        if !meta.is_file() {
            bail!("{} is not a regular file", self.describe(name));
        }
        if meta.uid() != euid() {
            bail!("{} is owned by uid {}, not by the current user (uid {})", self.describe(name), meta.uid(), euid());
        }
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            bail!(
                "{} is accessible to other users (mode {mode:03o}); it must be 0600. \
                 Fix with `chmod 600` if you trust its contents, or delete it to generate a new one.",
                self.describe(name)
            );
        }
        if has_extended_acl(file.as_raw_fd()).with_context(|| format!("reading the ACL of {}", self.describe(name)))? {
            bail!(
                "{} has an access control list that may grant other users access. Remove it with `chmod -N` if you \
                 trust its contents, or delete the file to generate a new one.",
                self.describe(name)
            );
        }
        Ok(meta.len())
    }

    /// Reads a secret. `Ok(None)` if it does not exist; an error if it exists
    /// but is not a private regular file of ours, or is empty.
    pub fn read_secret(&self, name: &str) -> Result<Option<Vec<u8>>> {
        let Some(mut file) = self.open_entry(name)? else {
            return Ok(None);
        };
        let len = self.verify_secret(&file, name)?;
        if len > MAX_SECRET_BYTES {
            bail!("{} is implausibly large for a secret ({len} bytes)", self.describe(name));
        }
        let mut bytes = Vec::with_capacity(len as usize);
        file.read_to_end(&mut bytes).with_context(|| format!("reading {}", self.describe(name)))?;
        if bytes.is_empty() {
            bail!("{} is empty; delete it to generate a new one", self.describe(name));
        }
        Ok(Some(bytes))
    }

    /// Reads a non-secret regular file (e.g. a certificate). `Ok(None)` if absent.
    pub fn read_public(&self, name: &str) -> Result<Option<Vec<u8>>> {
        let Some(mut file) = self.open_entry(name)? else {
            return Ok(None);
        };
        let meta = file.metadata()?;
        if !meta.is_file() {
            bail!("{} is not a regular file", self.describe(name));
        }
        if meta.len() > MAX_SECRET_BYTES {
            bail!("{} is implausibly large ({} bytes)", self.describe(name), meta.len());
        }
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        file.read_to_end(&mut bytes).with_context(|| format!("reading {}", self.describe(name)))?;
        Ok(Some(bytes))
    }

    /// Removes an entry. Returns whether something was removed.
    pub fn remove(&self, name: &str) -> Result<bool> {
        let c_name = component(name)?;
        // SAFETY: valid dirfd and NUL-terminated name.
        if unsafe { libc::unlinkat(self.fd.as_raw_fd(), c_name.as_ptr(), 0) } == 0 {
            return Ok(true);
        }
        let err = last_os_error();
        if err.raw_os_error() == Some(libc::ENOENT) {
            Ok(false)
        } else {
            Err(err).with_context(|| format!("removing {}", self.describe(name)))
        }
    }

    /// Atomically installs a new secret called `name` with mode 0600.
    ///
    /// Returns `Ok(false)` — leaving the existing entry untouched — if `name`
    /// already exists, including when another process won the race.
    ///
    /// The bytes are written to a fresh temporary file that is verified
    /// (regular, ours, 0600, no inherited ACL) *before* anything is written to
    /// it, then linked into place; a hard link is an atomic "create if absent".
    pub fn install_secret(&self, name: &str, bytes: &[u8]) -> Result<bool> {
        let c_name = component(name)?;
        // Never install something `read_secret` would then refuse to load.
        if bytes.is_empty() {
            bail!("refusing to install an empty secret as {}", self.describe(name));
        }
        if bytes.len() as u64 > MAX_SECRET_BYTES {
            bail!("refusing to install a {} byte secret as {} (limit {MAX_SECRET_BYTES})", bytes.len(), self.describe(name));
        }
        let nonce = ring::digest::digest(
            &ring::digest::SHA256,
            format!("{:?}{}{:?}", std::time::SystemTime::now(), std::process::id(), std::thread::current().id()).as_bytes(),
        );
        let tmp_name = format!(".{name}.{}.tmp", hex::encode(&nonce.as_ref()[..8]));
        let c_tmp = component(&tmp_name)?;
        let dirfd = self.fd.as_raw_fd();

        // O_EXCL: never reuses an existing file (whose permissions the mode
        // argument would not have applied to) and never follows a symlink.
        let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: valid dirfd and name; the mode is passed as the variadic argument.
        let raw = unsafe { libc::openat(dirfd, c_tmp.as_ptr(), flags, 0o600 as libc::c_uint) };
        if raw < 0 {
            return Err(last_os_error()).with_context(|| format!("creating {}", self.describe(&tmp_name)));
        }
        // SAFETY: `raw` is a freshly opened descriptor we own.
        let mut file = unsafe { File::from_raw_fd(raw) };
        let cleanup = || unsafe {
            libc::unlinkat(dirfd, c_tmp.as_ptr(), 0);
        };

        let written = (|| -> Result<()> {
            // Verify the new file *before* writing: an inherited ACL (or an
            // unexpected umask interaction) must not expose even one byte.
            self.verify_secret(&file, &tmp_name)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            Ok(())
        })();
        if let Err(e) = written {
            cleanup();
            return Err(e);
        }

        // SAFETY: both names are valid, relative to the same verified directory.
        let rc = unsafe { libc::linkat(dirfd, c_tmp.as_ptr(), dirfd, c_name.as_ptr(), 0) };
        let link_err = (rc != 0).then(last_os_error);
        cleanup();
        match link_err {
            None => Ok(true),
            Some(e) if e.kind() == ErrorKind::AlreadyExists => Ok(false),
            Some(e) => Err(e).with_context(|| format!("installing {}", self.describe(name))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("opensky-secret-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        let _ = std::fs::remove_file(&p);
        p
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn chmod(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn err_text<T>(r: Result<T>) -> String {
        format!("{:#}", r.err().expect("expected an error"))
    }

    #[test]
    fn install_read_remove_roundtrip() {
        let path = temp_path("roundtrip");
        assert!(PrivateDir::open(&path).unwrap().is_none(), "absent directory is not an error");
        let dir = PrivateDir::open_or_create(&path).unwrap();
        assert_eq!(mode(&path), 0o700);

        assert_eq!(dir.read_secret("key").unwrap(), None);
        assert!(!dir.exists("key").unwrap());
        assert!(dir.install_secret("key", b"s3cret").unwrap());
        assert!(dir.exists("key").unwrap());
        assert_eq!(mode(&path.join("key")), 0o600);
        assert_eq!(dir.read_secret("key").unwrap().unwrap(), b"s3cret");

        assert!(!dir.install_secret("key", b"other").unwrap(), "never overwrites");
        assert_eq!(dir.read_secret("key").unwrap().unwrap(), b"s3cret");
        let entries: Vec<_> = std::fs::read_dir(&path).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(entries.len(), 1, "no temp files left behind: {entries:?}");

        assert!(dir.remove("key").unwrap());
        assert!(!dir.remove("key").unwrap());
        std::fs::remove_dir_all(&path).unwrap();
    }

    #[test]
    fn empty_or_oversized_secrets_are_not_installed() {
        let path = temp_path("sizes");
        let dir = PrivateDir::open_or_create(&path).unwrap();
        assert!(err_text(dir.install_secret("key", b"")).contains("empty"));
        let huge = vec![1u8; MAX_SECRET_BYTES as usize + 1];
        assert!(err_text(dir.install_secret("key", &huge)).contains("limit"));
        assert!(!dir.exists("key").unwrap(), "nothing was installed");
        assert_eq!(std::fs::read_dir(&path).unwrap().count(), 0, "and no temp file was left");
        // The largest allowed secret round-trips.
        let max = vec![7u8; MAX_SECRET_BYTES as usize];
        assert!(dir.install_secret("key", &max).unwrap());
        assert_eq!(dir.read_secret("key").unwrap().unwrap().len(), max.len());
        std::fs::remove_dir_all(&path).unwrap();
    }

    #[test]
    fn names_must_be_plain_components() {
        let path = temp_path("names");
        let dir = PrivateDir::open_or_create(&path).unwrap();
        for bad in ["", ".", "..", "a/b", "../escape", "nul\0byte"] {
            assert!(dir.install_secret(bad, b"x").is_err(), "{bad:?}");
            assert!(dir.read_secret(bad).is_err(), "{bad:?}");
            assert!(dir.exists(bad).is_err(), "{bad:?}");
        }
        std::fs::remove_dir_all(&path).unwrap();
    }

    #[test]
    fn unsafe_directories_are_refused() {
        let path = temp_path("dir-mode");
        std::fs::create_dir_all(&path).unwrap();
        for bad in [0o777, 0o770, 0o702, 0o720] {
            chmod(&path, bad);
            assert!(err_text(PrivateDir::open(&path)).contains("writable by other users"), "{bad:o}");
            assert!(PrivateDir::open_or_create(&path).is_err());
        }
        chmod(&path, 0o755); // readable by others is fine; they cannot change entries
        assert!(PrivateDir::open(&path).unwrap().is_some());

        // A symlink standing in for the directory is not followed.
        let link = temp_path("dir-link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(err_text(PrivateDir::open(&link)).contains("not a directory"));
        assert!(PrivateDir::open_or_create(&link).is_err());
        // Nor is a regular file acceptable.
        let file = temp_path("dir-file");
        std::fs::write(&file, b"x").unwrap();
        assert!(PrivateDir::open(&file).is_err());
        std::fs::remove_file(&file).unwrap();
        std::fs::remove_file(&link).unwrap();
        std::fs::remove_dir_all(&path).unwrap();
    }

    #[test]
    fn unsafe_secret_files_are_refused() {
        let path = temp_path("file-checks");
        let dir = PrivateDir::open_or_create(&path).unwrap();
        dir.install_secret("key", b"s3cret").unwrap();
        let key = path.join("key");

        for bad in [0o644, 0o640, 0o604, 0o660] {
            chmod(&key, bad);
            assert!(err_text(dir.read_secret("key")).contains("accessible to other users"), "{bad:o}");
        }
        chmod(&key, 0o600);
        assert!(dir.read_secret("key").unwrap().is_some());

        // Empty file.
        std::fs::write(&key, b"").unwrap();
        assert!(err_text(dir.read_secret("key")).contains("is empty"));

        // A symlink in place of the secret, even to a perfectly good file.
        std::fs::remove_file(&key).unwrap();
        dir.install_secret("real", b"s3cret").unwrap();
        std::os::unix::fs::symlink(path.join("real"), &key).unwrap();
        assert!(err_text(dir.read_secret("key")).contains("is a symlink"));
        assert!(dir.exists("key").unwrap(), "exists() reports the symlink itself");
        assert!(!dir.install_secret("key", b"new").unwrap(), "and install will not replace it");

        // A directory or FIFO under the secret's name.
        std::fs::remove_file(&key).unwrap();
        std::fs::create_dir(&key).unwrap();
        assert!(dir.read_secret("key").is_err());
        std::fs::remove_dir(&key).unwrap();
        let c = CString::new(key.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        assert!(err_text(dir.read_secret("key")).contains("not a regular file"), "a FIFO must not hang or be read");
        std::fs::remove_dir_all(&path).unwrap();
    }

    /// The directory is verified once and then used through its descriptor, so
    /// replacing its *path* afterwards cannot redirect secrets anywhere else.
    #[test]
    fn operations_stay_anchored_when_the_path_is_replaced() {
        let path = temp_path("anchor");
        let dir = PrivateDir::open_or_create(&path).unwrap();
        dir.install_secret("old", b"before").unwrap();

        // Someone with control of the parent moves our directory aside and
        // puts a different one at the same path.
        let moved = temp_path("anchor-moved");
        std::fs::rename(&path, &moved).unwrap();
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("old"), b"planted").unwrap();
        chmod(&path.join("old"), 0o600);

        // Reads come from the directory that was verified, not the impostor.
        assert_eq!(dir.read_secret("old").unwrap().unwrap(), b"before");
        // Writes land there too.
        assert!(dir.install_secret("new", b"after").unwrap());
        assert_eq!(std::fs::read(moved.join("new")).unwrap(), b"after");
        assert!(!path.join("new").exists(), "nothing was written into the replacement directory");
        let stray: Vec<_> = std::fs::read_dir(&path).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(stray, vec![std::ffi::OsString::from("old")], "not even a temporary file");
        // And removal is anchored as well.
        assert!(dir.remove("old").unwrap());
        assert!(!moved.join("old").exists());
        assert!(path.join("old").exists());

        std::fs::remove_dir_all(&path).unwrap();
        std::fs::remove_dir_all(&moved).unwrap();
    }

    /// The same, with a symlink swapped in: a later open through the path sees
    /// a symlink and refuses, while the existing handle is unaffected.
    #[test]
    fn a_swapped_in_symlink_is_refused_on_reopen() {
        let path = temp_path("swap");
        let dir = PrivateDir::open_or_create(&path).unwrap();
        let moved = temp_path("swap-moved");
        let attacker = temp_path("swap-attacker");
        std::fs::rename(&path, &moved).unwrap();
        std::fs::create_dir(&attacker).unwrap();
        std::os::unix::fs::symlink(&attacker, &path).unwrap();

        assert!(dir.install_secret("key", b"s3cret").unwrap());
        assert!(moved.join("key").exists());
        assert_eq!(std::fs::read_dir(&attacker).unwrap().count(), 0, "nothing reached the symlink's target");
        assert!(PrivateDir::open(&path).is_err());

        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir_all(&moved).unwrap();
        std::fs::remove_dir_all(&attacker).unwrap();
    }

    #[cfg(target_os = "macos")]
    mod acl {
        use super::*;
        use std::process::Command;

        /// Adds an ACL entry with /bin/chmod, as an administrator or another
        /// tool might.
        fn add_acl(path: &Path, entry: &str) {
            let ok = Command::new("/bin/chmod").arg("+a").arg(entry).arg(path).status().unwrap().success();
            assert!(ok, "could not set ACL {entry:?} on {}", path.display());
        }

        fn clear_acl(path: &Path) {
            assert!(Command::new("/bin/chmod").arg("-N").arg(path).status().unwrap().success());
        }

        /// Mode bits say 0700, but an ACL lets everyone create and delete entries.
        #[test]
        fn directory_writable_through_an_acl_is_refused() {
            let path = temp_path("acl-dir");
            std::fs::create_dir(&path).unwrap();
            chmod(&path, 0o700);
            add_acl(&path, "everyone allow add_file,delete_child");
            assert_eq!(mode(&path), 0o700, "the mode bits look perfectly private");
            assert!(err_text(PrivateDir::open(&path)).contains("access control list"));
            assert!(PrivateDir::open_or_create(&path).is_err());
            assert_eq!(std::fs::read_dir(&path).unwrap().count(), 0, "nothing was written");

            clear_acl(&path);
            assert!(PrivateDir::open(&path).unwrap().is_some(), "fine once the ACL is removed");
            std::fs::remove_dir_all(&path).unwrap();
        }

        /// Mode bits say 0600, but an ACL lets everyone read the secret.
        #[test]
        fn secret_readable_through_an_acl_is_refused() {
            let path = temp_path("acl-file");
            let dir = PrivateDir::open_or_create(&path).unwrap();
            dir.install_secret("key", b"s3cret").unwrap();
            add_acl(&path.join("key"), "everyone allow read");
            assert_eq!(mode(&path.join("key")), 0o600);
            assert!(err_text(dir.read_secret("key")).contains("access control list"));

            clear_acl(&path.join("key"));
            assert_eq!(dir.read_secret("key").unwrap().unwrap(), b"s3cret");
            std::fs::remove_dir_all(&path).unwrap();
        }

        /// An inheritable ACL on the directory would be copied onto every new
        /// file. The directory is refused, so no secret is ever written there;
        /// and if such an ACL appears *after* the directory was verified, the
        /// new file is caught before any secret byte is written to it.
        #[test]
        fn inherited_acl_never_receives_secret_bytes() {
            let path = temp_path("acl-inherit");
            std::fs::create_dir(&path).unwrap();
            chmod(&path, 0o700);
            add_acl(&path, "everyone allow read,file_inherit");
            assert!(PrivateDir::open(&path).is_err());
            clear_acl(&path);

            // Verified while clean...
            let dir = PrivateDir::open(&path).unwrap().unwrap();
            // ...then an inheritable grant is added behind our back.
            add_acl(&path, "everyone allow read,file_inherit");
            assert!(err_text(dir.install_secret("key", b"s3cret")).contains("access control list"));
            let entries: Vec<_> = std::fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()).collect();
            assert!(entries.is_empty(), "no secret (and no temp file) was left behind: {entries:?}");
            clear_acl(&path);
            std::fs::remove_dir_all(&path).unwrap();
        }
    }
}
