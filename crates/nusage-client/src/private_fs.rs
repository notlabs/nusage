//! Secure private directory and credential file helpers (symlink rejection, owner/`0700`+`0600` verification on Unix, and RAII cleanup guards on error).

use std::fs::File;
use std::path::{Path, PathBuf};

use uuid::Uuid;

use crate::Error;

/// RAII guard that unlinks a private temporary/credential file on drop unless disarmed.
#[derive(Debug)]
pub(crate) struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    pub(crate) fn path(&self) -> &Path {
        self.path
            .as_deref()
            .expect("TempFileGuard path accessed after disarm")
    }

    /// Disarm the guard so the file is kept on disk and return its path.
    pub(crate) fn disarm(mut self) -> PathBuf {
        self.path.take().expect("TempFileGuard already disarmed")
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(unix)]
mod imp {
    use std::fs::{DirBuilder, File};
    use std::io::{ErrorKind, Read as _, Write as _};
    use std::os::fd::{AsFd, OwnedFd};
    use std::os::unix::fs::DirBuilderExt;
    use std::path::Path;

    use rustix::fs::{FileType, Mode, OFlags, fchmod, fstat, mkdirat, open, openat, renameat};
    use rustix::io::Errno;
    use rustix::process::{Uid, geteuid};

    use super::TempFileGuard;
    use crate::Error;

    const DIR_MODE_0700: Mode = Mode::RWXU;
    const FILE_MODE_0600: Mode = Mode::RUSR.union(Mode::WUSR);
    const ALL_PERM_BITS: Mode = Mode::RWXU.union(Mode::RWXG).union(Mode::RWXO);
    const GROUP_OTHER_BITS: Mode = Mode::RWXG.union(Mode::RWXO);

    fn io_err(kind: ErrorKind, msg: impl Into<String>) -> Error {
        Error::Io(std::io::Error::new(kind, msg.into()))
    }

    fn verify_and_tighten_dir_fd<Fd: AsFd>(fd: Fd, path: &Path) -> Result<(), Error> {
        let stat = fstat(&fd).map_err(|e| {
            io_err(
                std::io::Error::from(e).kind(),
                format!("stat private directory `{}`: {e}", path.display()),
            )
        })?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
            return Err(io_err(
                ErrorKind::InvalidInput,
                format!("expected private directory `{}`", path.display()),
            ));
        }
        let me = geteuid();
        if Uid::from_raw(stat.st_uid) != me {
            return Err(io_err(
                ErrorKind::PermissionDenied,
                format!(
                    "refusing to use directory `{}` owned by uid {} (expected {})",
                    path.display(),
                    stat.st_uid,
                    me.as_raw()
                ),
            ));
        }
        let current = Mode::from_raw_mode(stat.st_mode).intersection(ALL_PERM_BITS);
        if current != DIR_MODE_0700 {
            fchmod(&fd, DIR_MODE_0700).map_err(|e| {
                io_err(
                    std::io::Error::from(e).kind(),
                    format!("chmod 0700 private directory `{}`: {e}", path.display()),
                )
            })?;
            let after = fstat(&fd).map_err(|e| {
                io_err(
                    std::io::Error::from(e).kind(),
                    format!("re-stat private directory `{}`: {e}", path.display()),
                )
            })?;
            let verified = Mode::from_raw_mode(after.st_mode).intersection(ALL_PERM_BITS);
            if verified != DIR_MODE_0700 {
                return Err(io_err(
                    ErrorKind::PermissionDenied,
                    format!(
                        "private directory `{}` permissions remained {:o} after chmod 0700",
                        path.display(),
                        verified.bits()
                    ),
                ));
            }
        }
        Ok(())
    }

    fn verify_and_tighten_file_fd<Fd: AsFd>(fd: Fd, path: &Path) -> Result<(), Error> {
        let stat = fstat(&fd).map_err(|e| {
            io_err(
                std::io::Error::from(e).kind(),
                format!("stat private file `{}`: {e}", path.display()),
            )
        })?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            return Err(io_err(
                ErrorKind::InvalidInput,
                format!("expected regular file `{}`", path.display()),
            ));
        }
        let me = geteuid();
        if Uid::from_raw(stat.st_uid) != me {
            return Err(io_err(
                ErrorKind::PermissionDenied,
                format!(
                    "refusing to use file `{}` owned by uid {} (expected {})",
                    path.display(),
                    stat.st_uid,
                    me.as_raw()
                ),
            ));
        }
        let current = Mode::from_raw_mode(stat.st_mode).intersection(ALL_PERM_BITS);
        if current != FILE_MODE_0600 {
            fchmod(&fd, FILE_MODE_0600).map_err(|e| {
                io_err(
                    std::io::Error::from(e).kind(),
                    format!("chmod 0600 private file `{}`: {e}", path.display()),
                )
            })?;
            let after = fstat(&fd).map_err(|e| {
                io_err(
                    std::io::Error::from(e).kind(),
                    format!("re-stat private file `{}`: {e}", path.display()),
                )
            })?;
            let verified = Mode::from_raw_mode(after.st_mode).intersection(ALL_PERM_BITS);
            if verified != FILE_MODE_0600 {
                return Err(io_err(
                    ErrorKind::PermissionDenied,
                    format!(
                        "private file `{}` permissions remained {:o} after chmod 0600",
                        path.display(),
                        verified.bits()
                    ),
                ));
            }
        }
        Ok(())
    }

    pub(super) fn open_verified_private_dir(path: &Path) -> Result<OwnedFd, Error> {
        match std::fs::symlink_metadata(path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(io_err(
                        ErrorKind::PermissionDenied,
                        format!(
                            "refusing to use symlinked private directory `{}`",
                            path.display()
                        ),
                    ));
                }
                if !meta.is_dir() {
                    return Err(io_err(
                        ErrorKind::InvalidInput,
                        format!("expected private directory `{}`", path.display()),
                    ));
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                if let Some(parent) = path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    match std::fs::symlink_metadata(parent) {
                        Ok(_) => {}
                        Err(pe) if pe.kind() == ErrorKind::NotFound => {
                            std::fs::create_dir_all(parent)?;
                        }
                        Err(pe) => return Err(Error::Io(pe)),
                    }
                }
                let mut builder = DirBuilder::new();
                builder.mode(0o700);
                match builder.create(path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(Error::Io(e)),
                }
            }
            Err(err) => return Err(Error::Io(err)),
        }

        let fd = open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(|e| match e {
            Errno::LOOP => io_err(
                ErrorKind::PermissionDenied,
                format!(
                    "refusing to use symlinked private directory `{}`",
                    path.display()
                ),
            ),
            other => {
                let io = std::io::Error::from(other);
                io_err(
                    io.kind(),
                    format!("open private directory `{}`: {io}", path.display()),
                )
            }
        })?;
        verify_and_tighten_dir_fd(&fd, path)?;
        Ok(fd)
    }

    pub(super) fn open_verified_private_subdir(
        parent_fd: &OwnedFd,
        child_name: &str,
        full_path: &Path,
    ) -> Result<OwnedFd, Error> {
        match mkdirat(parent_fd, child_name, DIR_MODE_0700) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(e) => {
                let io = std::io::Error::from(e);
                return Err(io_err(
                    io.kind(),
                    format!("create private directory `{}`: {io}", full_path.display()),
                ));
            }
        }
        let fd = openat(
            parent_fd,
            child_name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(|e| match e {
            Errno::LOOP => io_err(
                ErrorKind::PermissionDenied,
                format!(
                    "refusing to use symlinked private directory `{}`",
                    full_path.display()
                ),
            ),
            other => {
                let io = std::io::Error::from(other);
                io_err(
                    io.kind(),
                    format!("open private directory `{}`: {io}", full_path.display()),
                )
            }
        })?;
        verify_and_tighten_dir_fd(&fd, full_path)?;
        Ok(fd)
    }

    pub(super) fn write_private_file_in_fd<F>(
        dir_fd: &OwnedFd,
        dir_path: &Path,
        file_name: &str,
        write_fn: F,
    ) -> Result<TempFileGuard, Error>
    where
        F: FnOnce(&mut File) -> Result<(), Error>,
    {
        let full_path = dir_path.join(file_name);
        let fd = openat(
            dir_fd,
            file_name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW,
            FILE_MODE_0600,
        )
        .map_err(|e| {
            let io = std::io::Error::from(e);
            io_err(
                io.kind(),
                format!("create private file `{}`: {io}", full_path.display()),
            )
        })?;
        // Arm the cleanup guard immediately upon file creation so any subsequent metadata,
        // write, or sync error unlinks the file.
        let guard = TempFileGuard::new(full_path.clone());
        verify_and_tighten_file_fd(&fd, &full_path)?;
        let mut file = File::from(fd);
        write_fn(&mut file)?;
        file.sync_all()?;
        Ok(guard)
    }

    pub(super) fn write_private_file_atomic(path: &Path, bytes: &[u8]) -> Result<(), Error> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let file_name = path.file_name().and_then(|n| n.to_str()).ok_or_else(|| {
            io_err(
                ErrorKind::InvalidInput,
                format!("invalid private file path `{}`", path.display()),
            )
        })?;
        let dir_fd = open_verified_private_dir(parent)?;
        if let Ok(meta) = std::fs::symlink_metadata(path)
            && meta.file_type().is_symlink()
        {
            return Err(io_err(
                ErrorKind::PermissionDenied,
                format!("refusing to overwrite symlink `{}`", path.display()),
            ));
        }
        let tmp_name = format!(".{file_name}.tmp.{}", uuid::Uuid::new_v4().simple());
        let guard = write_private_file_in_fd(&dir_fd, parent, &tmp_name, |f| {
            f.write_all(bytes)?;
            Ok(())
        })?;
        renameat(&dir_fd, &tmp_name, &dir_fd, file_name).map_err(|e| {
            let io = std::io::Error::from(e);
            io_err(
                io.kind(),
                format!("install private file `{}`: {io}", path.display()),
            )
        })?;
        let _ = guard.disarm();
        Ok(())
    }

    pub(super) fn read_and_unlink_private_file(path: &Path) -> Result<String, Error> {
        let fd =
            open(path, OFlags::RDONLY | OFlags::NOFOLLOW, Mode::empty()).map_err(|e| match e {
                Errno::LOOP => io_err(
                    ErrorKind::PermissionDenied,
                    format!(
                        "refusing to read symlinked credential file `{}`",
                        path.display()
                    ),
                ),
                other => {
                    let io = std::io::Error::from(other);
                    io_err(
                        io.kind(),
                        format!("open credential file `{}`: {io}", path.display()),
                    )
                }
            })?;
        let stat = fstat(&fd).map_err(|e| {
            let io = std::io::Error::from(e);
            io_err(
                io.kind(),
                format!("stat credential file `{}`: {io}", path.display()),
            )
        })?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            return Err(io_err(
                ErrorKind::InvalidInput,
                format!("refusing to read non-regular file `{}`", path.display()),
            ));
        }
        let me = geteuid();
        if Uid::from_raw(stat.st_uid) != me {
            return Err(io_err(
                ErrorKind::PermissionDenied,
                format!(
                    "refusing to read credential file `{}` owned by uid {} (expected {})",
                    path.display(),
                    stat.st_uid,
                    me.as_raw()
                ),
            ));
        }
        let group_other = Mode::from_raw_mode(stat.st_mode).intersection(GROUP_OTHER_BITS);
        if !group_other.is_empty() {
            return Err(io_err(
                ErrorKind::PermissionDenied,
                format!(
                    "refusing to read credential file `{}` with non-private mode {:o}",
                    path.display(),
                    Mode::from_raw_mode(stat.st_mode)
                        .intersection(ALL_PERM_BITS)
                        .bits()
                ),
            ));
        }
        // Only unlink after ownership, file type, symlink, and mode checks succeed.
        let _unlink_guard = TempFileGuard::new(path.to_path_buf());
        let mut file = File::from(fd);
        let mut raw = String::new();
        file.read_to_string(&mut raw)?;
        Ok(raw)
    }
}

#[cfg(not(unix))]
mod imp {
    use std::fs::{File, OpenOptions};
    use std::io::{ErrorKind, Read as _, Write as _};
    use std::path::Path;

    use super::TempFileGuard;
    use crate::Error;

    fn io_err(kind: ErrorKind, msg: impl Into<String>) -> Error {
        Error::Io(std::io::Error::new(kind, msg.into()))
    }

    pub(super) fn ensure_dir_no_symlink(path: &Path) -> Result<(), Error> {
        match std::fs::symlink_metadata(path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(io_err(
                        ErrorKind::PermissionDenied,
                        format!(
                            "refusing to use symlinked private directory `{}`",
                            path.display()
                        ),
                    ));
                }
                if !meta.is_dir() {
                    return Err(io_err(
                        ErrorKind::InvalidInput,
                        format!("expected private directory `{}`", path.display()),
                    ));
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                if let Some(parent) = path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    match std::fs::symlink_metadata(parent) {
                        Ok(_) => {}
                        Err(pe) if pe.kind() == ErrorKind::NotFound => {
                            std::fs::create_dir_all(parent)?;
                        }
                        Err(pe) => return Err(Error::Io(pe)),
                    }
                }
                match std::fs::create_dir(path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(Error::Io(e)),
                }
                let meta = std::fs::symlink_metadata(path)?;
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(io_err(
                        ErrorKind::PermissionDenied,
                        format!("refusing to use non-directory `{}`", path.display()),
                    ));
                }
            }
            Err(err) => return Err(Error::Io(err)),
        }
        Ok(())
    }

    pub(super) fn write_private_file_in_path<F>(
        dir_path: &Path,
        file_name: &str,
        write_fn: F,
    ) -> Result<TempFileGuard, Error>
    where
        F: FnOnce(&mut File) -> Result<(), Error>,
    {
        ensure_dir_no_symlink(dir_path)?;
        let full_path = dir_path.join(file_name);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&full_path)?;
        let guard = TempFileGuard::new(full_path);
        write_fn(&mut file)?;
        file.sync_all()?;
        Ok(guard)
    }

    pub(super) fn write_private_file_atomic(path: &Path, bytes: &[u8]) -> Result<(), Error> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let file_name = path.file_name().and_then(|n| n.to_str()).ok_or_else(|| {
            io_err(
                ErrorKind::InvalidInput,
                format!("invalid private file path `{}`", path.display()),
            )
        })?;
        ensure_dir_no_symlink(parent)?;
        if let Ok(meta) = std::fs::symlink_metadata(path)
            && meta.file_type().is_symlink()
        {
            return Err(io_err(
                ErrorKind::PermissionDenied,
                format!("refusing to overwrite symlink `{}`", path.display()),
            ));
        }
        let tmp_name = format!(".{file_name}.tmp.{}", uuid::Uuid::new_v4().simple());
        let guard = write_private_file_in_path(parent, &tmp_name, |f| {
            f.write_all(bytes)?;
            Ok(())
        })?;
        std::fs::rename(guard.path(), path)?;
        let _ = guard.disarm();
        Ok(())
    }

    pub(super) fn read_and_unlink_private_file(path: &Path) -> Result<String, Error> {
        let meta = std::fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink() {
            return Err(io_err(
                ErrorKind::PermissionDenied,
                format!(
                    "refusing to read symlinked credential file `{}`",
                    path.display()
                ),
            ));
        }
        if !meta.is_file() {
            return Err(io_err(
                ErrorKind::InvalidInput,
                format!("refusing to read non-regular file `{}`", path.display()),
            ));
        }
        let mut file = File::open(path)?;
        let _unlink_guard = TempFileGuard::new(path.to_path_buf());
        let mut raw = String::new();
        file.read_to_string(&mut raw)?;
        Ok(raw)
    }
}

/// Ensure `dir` exists as a verified private directory (no symlinks, owner-only `0700` on Unix).
pub(crate) fn ensure_private_dir(dir: &Path) -> Result<(), Error> {
    #[cfg(unix)]
    {
        let _ = imp::open_verified_private_dir(dir)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        imp::ensure_dir_no_symlink(dir)
    }
}

/// Ensure `state_dir/subdir` exists as a verified private directory hierarchy and create a new `0600` file inside it, returning an RAII guard that unlinks the file on drop unless disarmed.
pub(crate) fn create_private_file_in_subdir<F>(
    state_dir: &Path,
    subdir: &str,
    file_name: &str,
    write_fn: F,
) -> Result<TempFileGuard, Error>
where
    F: FnOnce(&mut File) -> Result<(), Error>,
{
    let sub_path = state_dir.join(subdir);
    #[cfg(unix)]
    {
        let state_fd = imp::open_verified_private_dir(state_dir)?;
        let sub_fd = imp::open_verified_private_subdir(&state_fd, subdir, &sub_path)?;
        imp::write_private_file_in_fd(&sub_fd, &sub_path, file_name, write_fn)
    }
    #[cfg(not(unix))]
    {
        imp::ensure_dir_no_symlink(state_dir)?;
        imp::write_private_file_in_path(&sub_path, file_name, write_fn)
    }
}

/// Atomically write a private `0600` file inside a verified private parent directory.
pub(crate) fn write_private_file_atomic(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    imp::write_private_file_atomic(path, bytes)
}

/// Verify that `path` is a private regular file (not a symlink, owned by current user, no group/other permissions on Unix), read its contents from the verified descriptor, and unlink it immediately afterward.
pub(crate) fn read_and_unlink_private_file(path: &Path) -> Result<String, Error> {
    imp::read_and_unlink_private_file(path)
}

/// Verify that a directory is not a symlink before scanning/cleaning files inside it.
pub(crate) fn is_verified_non_symlink_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
}

/// Create a random unique file name with the given prefix and `.json` suffix.
pub(crate) fn unique_json_name(prefix: &str) -> String {
    format!("{prefix}-{}.json", Uuid::new_v4().simple())
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;

    fn test_temp_dir(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "nusage-privfs-{label}-{}-{}",
            std::process::id(),
            Uuid::new_v4().simple()
        ))
    }

    #[test]
    fn write_failure_after_creation_cleans_up_file_via_raii_guard() {
        let base = test_temp_dir("write-fail");
        let name = unique_json_name("hdr");
        let expected = base.join("headers").join(&name);

        let err = create_private_file_in_subdir(&base, "headers", &name, |file| {
            file.write_all(b"partial-secret")?;
            assert!(expected.exists(), "file should exist during write");
            Err(Error::Io(std::io::Error::other("simulated write failure")))
        })
        .unwrap_err();
        assert!(err.to_string().contains("simulated write failure"), "{err}");
        assert!(
            !expected.exists(),
            "RAII guard must unlink credential file on write/sync failure"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_dirs_symlinked_files_and_world_readable_files() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let base = test_temp_dir("symlinks");
        let target_dir = base.join("real-target");
        std::fs::create_dir_all(&target_dir).unwrap();

        // 1. Symlinked state_dir is rejected.
        let sym_state = base.join("sym-state");
        symlink(&target_dir, &sym_state).unwrap();
        let err = create_private_file_in_subdir(&sym_state, "headers", "a.json", |f| {
            f.write_all(b"{}")?;
            Ok(())
        })
        .unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err}");

        // 2. Symlinked headers subdir is rejected.
        let real_state = base.join("real-state");
        std::fs::create_dir_all(&real_state).unwrap();
        symlink(&target_dir, real_state.join("headers")).unwrap();
        let err = create_private_file_in_subdir(&real_state, "headers", "b.json", |f| {
            f.write_all(b"{}")?;
            Ok(())
        })
        .unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err}");

        // 3. Symlinked credential file is rejected by read_and_unlink without deleting target.
        let victim = base.join("victim.json");
        std::fs::write(&victim, r#"{"Authorization":"Bearer victim"}"#).unwrap();
        std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o600)).unwrap();
        let sym_file = base.join("sym-headers.json");
        symlink(&victim, &sym_file).unwrap();
        let err = read_and_unlink_private_file(&sym_file).unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err}");
        assert!(victim.exists(), "target file must not be deleted");
        assert!(sym_file.symlink_metadata().is_ok(), "symlink left intact");

        // 4. Non-private (0644) credential file is rejected by read_and_unlink.
        let leaky = base.join("leaky.json");
        std::fs::write(&leaky, r#"{"Authorization":"Bearer leaky"}"#).unwrap();
        std::fs::set_permissions(&leaky, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = read_and_unlink_private_file(&leaky).unwrap_err();
        assert!(err.to_string().contains("non-private mode"), "{err}");
        assert!(leaky.exists(), "rejected file should not be unlinked");

        // 5. Valid 0600 file is read and immediately unlinked.
        let valid = base.join("valid.json");
        std::fs::write(&valid, r#"{"Authorization":"Bearer ok"}"#).unwrap();
        std::fs::set_permissions(&valid, std::fs::Permissions::from_mode(0o600)).unwrap();
        let content = read_and_unlink_private_file(&valid).unwrap();
        assert_eq!(content, r#"{"Authorization":"Bearer ok"}"#);
        assert!(!valid.exists(), "valid credential file must be unlinked");

        let _ = std::fs::remove_dir_all(&base);
    }
}
