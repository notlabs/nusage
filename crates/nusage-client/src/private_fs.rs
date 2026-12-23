//! Secure private directory and credential file helpers (symlink rejection, owner/`0700`+`0600` verification on Unix, explicit fail-closed behavior on non-Unix, and RAII cleanup guards on error).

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
    #[cfg_attr(not(unix), allow(dead_code))]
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

    use rustix::fs::{
        AtFlags, FileType, Mode, OFlags, fchmod, fstat, mkdirat, open, openat, renameat, statat,
        unlinkat,
    };
    use rustix::io::Errno;
    use rustix::process::{Uid, geteuid};

    use super::TempFileGuard;
    use crate::Error;

    const DIR_MODE_0700: Mode = Mode::RWXU;
    const FILE_MODE_0600: Mode = Mode::RUSR.union(Mode::WUSR);
    const ALL_MODE_BITS: Mode = Mode::SUID
        .union(Mode::SGID)
        .union(Mode::SVTX)
        .union(Mode::RWXU)
        .union(Mode::RWXG)
        .union(Mode::RWXO);

    pub(super) const SUPPORTED: bool = true;

    fn io_err(kind: ErrorKind, msg: impl Into<String>) -> Error {
        Error::Io(std::io::Error::new(kind, msg.into()))
    }

    fn verify_dir_fd_strict<Fd: AsFd>(fd: Fd, path: &Path) -> Result<(), Error> {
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
        let current = Mode::from_raw_mode(stat.st_mode).intersection(ALL_MODE_BITS);
        if current != DIR_MODE_0700 {
            return Err(io_err(
                ErrorKind::PermissionDenied,
                format!(
                    "refusing to use private directory `{}` with non-private mode {:o} (expected 700)",
                    path.display(),
                    current.bits()
                ),
            ));
        }
        Ok(())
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
        let current = Mode::from_raw_mode(stat.st_mode).intersection(ALL_MODE_BITS);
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
            let verified = Mode::from_raw_mode(after.st_mode).intersection(ALL_MODE_BITS);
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

    fn verify_private_file_fd_readonly<Fd: AsFd>(fd: Fd, path: &Path) -> Result<(), Error> {
        let stat = fstat(&fd).map_err(|e| {
            let io = std::io::Error::from(e);
            io_err(
                io.kind(),
                format!("stat private file `{}`: {io}", path.display()),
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
                    "refusing to read private file `{}` owned by uid {} (expected {})",
                    path.display(),
                    stat.st_uid,
                    me.as_raw()
                ),
            ));
        }
        let current = Mode::from_raw_mode(stat.st_mode).intersection(ALL_MODE_BITS);
        if current != FILE_MODE_0600 {
            return Err(io_err(
                ErrorKind::PermissionDenied,
                format!(
                    "refusing to read private file `{}` with non-private mode {:o} (expected 600)",
                    path.display(),
                    current.bits()
                ),
            ));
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
        let current = Mode::from_raw_mode(stat.st_mode).intersection(ALL_MODE_BITS);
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
            let verified = Mode::from_raw_mode(after.st_mode).intersection(ALL_MODE_BITS);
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

    /// Open a caller-selected parent directory without changing permissions on any existing directory, rejecting symlinks and non-directories.
    fn open_caller_parent_dir(path: &Path, create_if_missing: bool) -> Result<OwnedFd, Error> {
        match std::fs::symlink_metadata(path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(io_err(
                        ErrorKind::PermissionDenied,
                        format!("refusing to use symlinked directory `{}`", path.display()),
                    ));
                }
                if !meta.is_dir() {
                    return Err(io_err(
                        ErrorKind::InvalidInput,
                        format!("expected directory `{}`", path.display()),
                    ));
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound && create_if_missing => {
                std::fs::create_dir_all(path)?;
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
                format!("refusing to use symlinked directory `{}`", path.display()),
            ),
            other => {
                let io = std::io::Error::from(other);
                io_err(
                    io.kind(),
                    format!("open directory `{}`: {io}", path.display()),
                )
            }
        })?;
        let stat = fstat(&fd).map_err(|e| {
            io_err(
                std::io::Error::from(e).kind(),
                format!("stat directory `{}`: {e}", path.display()),
            )
        })?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
            return Err(io_err(
                ErrorKind::InvalidInput,
                format!("expected directory `{}`", path.display()),
            ));
        }
        Ok(fd)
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
        // Preserve permissions on caller-selected existing parent directories (such as CWD or
        // `/tmp`), while still rejecting symlinks and creating the endpoint file itself `0600`.
        let dir_fd = open_caller_parent_dir(parent, true)?;
        match statat(&dir_fd, file_name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) => {
                let kind = FileType::from_raw_mode(st.st_mode);
                if kind == FileType::Symlink {
                    return Err(io_err(
                        ErrorKind::PermissionDenied,
                        format!("refusing to overwrite symlink `{}`", path.display()),
                    ));
                }
                if kind != FileType::RegularFile {
                    return Err(io_err(
                        ErrorKind::InvalidInput,
                        format!(
                            "refusing to overwrite non-regular file `{}`",
                            path.display()
                        ),
                    ));
                }
                let me = geteuid();
                if Uid::from_raw(st.st_uid) != me {
                    return Err(io_err(
                        ErrorKind::PermissionDenied,
                        format!(
                            "refusing to overwrite file `{}` owned by uid {} (expected {})",
                            path.display(),
                            st.st_uid,
                            me.as_raw()
                        ),
                    ));
                }
            }
            Err(Errno::NOENT) => {}
            Err(e) => {
                let io = std::io::Error::from(e);
                return Err(io_err(
                    io.kind(),
                    format!("stat target file `{}`: {io}", path.display()),
                ));
            }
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
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let file_name = path.file_name().ok_or_else(|| {
            io_err(
                ErrorKind::InvalidInput,
                format!("invalid credential file path `{}`", path.display()),
            )
        })?;
        let parent_fd = open_caller_parent_dir(parent, false)?;
        let fd = openat(
            &parent_fd,
            file_name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .map_err(|e| match e {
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
        verify_private_file_fd_readonly(&fd, path)?;
        // Secondary RAII cleanup guard handles early I/O errors during read; successful reads
        // explicitly unlink via `unlinkat` on the verified parent directory fd and propagate any
        // unlink failure before accepting the credentials.
        let unlink_guard = TempFileGuard::new(path.to_path_buf());
        let mut file = File::from(fd);
        let mut raw = String::new();
        file.read_to_string(&mut raw)?;
        let unlink_res = unlinkat(&parent_fd, file_name, AtFlags::empty());
        let _ = unlink_guard.disarm();
        unlink_res.map_err(|e| {
            let io = std::io::Error::from(e);
            io_err(
                io.kind(),
                format!("unlink credential file `{}`: {io}", path.display()),
            )
        })?;
        Ok(raw)
    }

    pub(super) fn read_verified_private_file_in_subdir(
        state_dir: &Path,
        subdir: &str,
        file_name: &str,
    ) -> Result<Option<Vec<u8>>, Error> {
        let state_fd = match open(
            state_dir,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::LOOP) => {
                return Err(io_err(
                    ErrorKind::PermissionDenied,
                    format!(
                        "refusing to use symlinked private directory `{}`",
                        state_dir.display()
                    ),
                ));
            }
            Err(other) => {
                let io = std::io::Error::from(other);
                return Err(io_err(
                    io.kind(),
                    format!("open private directory `{}`: {io}", state_dir.display()),
                ));
            }
        };
        verify_dir_fd_strict(&state_fd, state_dir)?;

        let sub_path = state_dir.join(subdir);
        let sub_fd = match openat(
            &state_fd,
            subdir,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::LOOP) => {
                return Err(io_err(
                    ErrorKind::PermissionDenied,
                    format!(
                        "refusing to use symlinked private directory `{}`",
                        sub_path.display()
                    ),
                ));
            }
            Err(other) => {
                let io = std::io::Error::from(other);
                return Err(io_err(
                    io.kind(),
                    format!("open private directory `{}`: {io}", sub_path.display()),
                ));
            }
        };
        verify_dir_fd_strict(&sub_fd, &sub_path)?;

        let full_path = sub_path.join(file_name);
        let file_fd = match openat(
            &sub_fd,
            file_name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::LOOP) => {
                return Err(io_err(
                    ErrorKind::PermissionDenied,
                    format!(
                        "refusing to read symlinked private file `{}`",
                        full_path.display()
                    ),
                ));
            }
            Err(other) => {
                let io = std::io::Error::from(other);
                return Err(io_err(
                    io.kind(),
                    format!("open private file `{}`: {io}", full_path.display()),
                ));
            }
        };
        verify_private_file_fd_readonly(&file_fd, &full_path)?;
        let mut file = File::from(file_fd);
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(Some(bytes))
    }
}

#[cfg(not(unix))]
mod imp {
    use std::fs::File;
    use std::io::ErrorKind;
    use std::path::Path;

    use super::TempFileGuard;
    use crate::Error;

    pub(super) const SUPPORTED: bool = false;

    fn unsupported_private_fs(op: &str, path: &Path) -> Error {
        Error::Io(std::io::Error::new(
            ErrorKind::Unsupported,
            format!(
                "refusing to {op} `{}` without OS-enforced private owner/ACL verification on this platform (use `NUSAGE_SUPERVISOR=inprocess` or run without credential/endpoint files)",
                path.display()
            ),
        ))
    }

    pub(super) fn ensure_private_dir(path: &Path) -> Result<(), Error> {
        Err(unsupported_private_fs("initialize private directory", path))
    }

    pub(super) fn create_private_file_in_subdir<F>(
        state_dir: &Path,
        subdir: &str,
        file_name: &str,
        _write_fn: F,
    ) -> Result<TempFileGuard, Error>
    where
        F: FnOnce(&mut File) -> Result<(), Error>,
    {
        Err(unsupported_private_fs(
            "create private file",
            &state_dir.join(subdir).join(file_name),
        ))
    }

    pub(super) fn write_private_file_atomic(path: &Path, _bytes: &[u8]) -> Result<(), Error> {
        Err(unsupported_private_fs("write private file", path))
    }

    pub(super) fn read_and_unlink_private_file(path: &Path) -> Result<String, Error> {
        Err(unsupported_private_fs("read private credential file", path))
    }

    pub(super) fn read_verified_private_file_in_subdir(
        state_dir: &Path,
        subdir: &str,
        file_name: &str,
    ) -> Result<Option<Vec<u8>>, Error> {
        Err(unsupported_private_fs(
            "read verified private file",
            &state_dir.join(subdir).join(file_name),
        ))
    }
}

/// Whether private files can be made on this platform.
/// Where not, making, writing and reading one all fail.
pub(crate) const SUPPORTED: bool = imp::SUPPORTED;

/// Ensure `dir` exists as a verified private managed directory (no symlinks, owner-only `0700` on Unix; fails closed on unsupported platforms).
pub(crate) fn ensure_private_dir(dir: &Path) -> Result<(), Error> {
    #[cfg(unix)]
    {
        let _ = imp::open_verified_private_dir(dir)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        imp::ensure_private_dir(dir)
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
    #[cfg(unix)]
    {
        let sub_path = state_dir.join(subdir);
        let state_fd = imp::open_verified_private_dir(state_dir)?;
        let sub_fd = imp::open_verified_private_subdir(&state_fd, subdir, &sub_path)?;
        imp::write_private_file_in_fd(&sub_fd, &sub_path, file_name, write_fn)
    }
    #[cfg(not(unix))]
    {
        imp::create_private_file_in_subdir(state_dir, subdir, file_name, write_fn)
    }
}

/// Atomically write a private `0600` file without altering permissions on an existing caller-selected parent directory (still rejecting symlinks).
pub(crate) fn write_private_file_atomic(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    imp::write_private_file_atomic(path, bytes)
}

/// Verify that `path` is a private `0600` regular file (not a symlink, owned by current user on Unix), read its contents from the verified descriptor, and unlink it — propagating any unlink failure before returning credentials.
pub(crate) fn read_and_unlink_private_file(path: &Path) -> Result<String, Error> {
    imp::read_and_unlink_private_file(path)
}

/// Read `state_dir/subdir/file_name` only after verifying that `state_dir`, `subdir`, and the target file are non-symlink, owner-matched, and exact `0700`/`0600` on Unix.
pub(crate) fn read_verified_private_file_in_subdir(
    state_dir: &Path,
    subdir: &str,
    file_name: &str,
) -> Result<Option<Vec<u8>>, Error> {
    imp::read_verified_private_file_in_subdir(state_dir, subdir, file_name)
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
    use super::*;

    fn test_temp_dir(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "nusage-privfs-{label}-{}-{}",
            std::process::id(),
            Uuid::new_v4().simple()
        ))
    }

    #[cfg(unix)]
    #[test]
    fn write_failure_after_creation_cleans_up_file_via_raii_guard() {
        use std::io::Write as _;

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
        use std::io::Write as _;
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

    #[cfg(unix)]
    #[test]
    fn write_private_file_atomic_preserves_existing_0755_parent_dir_mode() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let base = test_temp_dir("preserve-0755");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o755)).unwrap();

        let ep = base.join("ep.json");
        write_private_file_atomic(&ep, br#"{"token":"secret"}"#).unwrap();

        let parent_mode = std::fs::metadata(&base).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            parent_mode, 0o755,
            "write_private_file_atomic must preserve existing caller directory permissions"
        );
        let file_mode = std::fs::metadata(&ep).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600, "endpoint file itself must be 0600");

        // Symlinked target file is still rejected.
        let sym_target = base.join("sym-ep.json");
        symlink(&ep, &sym_target).unwrap();
        let err = write_private_file_atomic(&sym_target, b"{}").unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err}");

        // Symlinked parent directory is still rejected.
        let sym_parent = base.join("sym-parent");
        symlink(&base, &sym_parent).unwrap();
        let err = write_private_file_atomic(&sym_parent.join("ep2.json"), b"{}").unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err}");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn read_and_unlink_rejects_unremovable_file_in_0500_directory() {
        use std::os::unix::fs::PermissionsExt;

        let base = test_temp_dir("readonly-dir");
        let ro_dir = base.join("ro");
        std::fs::create_dir_all(&ro_dir).unwrap();
        let cred = ro_dir.join("headers.json");
        std::fs::write(&cred, r#"{"Authorization":"Bearer stuck"}"#).unwrap();
        std::fs::set_permissions(&cred, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o500)).unwrap();

        let res = read_and_unlink_private_file(&cred);

        // Restore write bit before assertions/cleanup so temp dir can always be removed.
        let _ = std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o700));
        let err = res.expect_err("must reject credential file when unlink fails in 0500 dir");
        assert!(
            err.to_string().contains("unlink credential file"),
            "expected unlink error, got: {err}"
        );
        assert!(cred.exists(), "file could not be unlinked in 0500 dir");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn read_verified_private_file_in_subdir_enforces_dir_and_file_privacy() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let base = test_temp_dir("read-verified");
        let state = base.join("state");
        let endpoints = state.join("endpoints");
        std::fs::create_dir_all(&endpoints).unwrap();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&endpoints, std::fs::Permissions::from_mode(0o700)).unwrap();

        let ep = endpoints.join("mcp-demo.json");
        std::fs::write(&ep, br#"{"ok":true}"#).unwrap();
        std::fs::set_permissions(&ep, std::fs::Permissions::from_mode(0o600)).unwrap();

        // Valid 0700/0700/0600 succeeds.
        let bytes = read_verified_private_file_in_subdir(&state, "endpoints", "mcp-demo.json")
            .unwrap()
            .expect("verified bytes");
        assert_eq!(bytes, br#"{"ok":true}"#);

        // Non-private file (0644) is rejected.
        std::fs::set_permissions(&ep, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            read_verified_private_file_in_subdir(&state, "endpoints", "mcp-demo.json").is_err()
        );
        // Exact 0600 is required (0400 and 0700 files must be rejected).
        std::fs::set_permissions(&ep, std::fs::Permissions::from_mode(0o400)).unwrap();
        assert!(
            read_verified_private_file_in_subdir(&state, "endpoints", "mcp-demo.json").is_err()
        );
        assert!(read_and_unlink_private_file(&ep).is_err());
        assert!(ep.exists(), "rejected 0400 file must not be unlinked");
        std::fs::set_permissions(&ep, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            read_verified_private_file_in_subdir(&state, "endpoints", "mcp-demo.json").is_err()
        );
        assert!(read_and_unlink_private_file(&ep).is_err());
        assert!(ep.exists(), "rejected 0700 file must not be unlinked");
        std::fs::set_permissions(&ep, std::fs::Permissions::from_mode(0o600)).unwrap();

        // Non-private endpoints dir (0755) and non-0700 dir (0500) are rejected.
        std::fs::set_permissions(&endpoints, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            read_verified_private_file_in_subdir(&state, "endpoints", "mcp-demo.json").is_err()
        );
        std::fs::set_permissions(&endpoints, std::fs::Permissions::from_mode(0o500)).unwrap();
        let res_0500 = read_verified_private_file_in_subdir(&state, "endpoints", "mcp-demo.json");
        std::fs::set_permissions(&endpoints, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(res_0500.is_err(), "0500 managed directory must be rejected");

        // Exact 0700 is also required on state_dir itself (0500 rejected).
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o500)).unwrap();
        let res_state_0500 =
            read_verified_private_file_in_subdir(&state, "endpoints", "mcp-demo.json");
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            res_state_0500.is_err(),
            "0500 managed state directory must be rejected"
        );

        // Symlinked file is rejected.
        let sym = endpoints.join("mcp-sym.json");
        symlink(&ep, &sym).unwrap();
        assert!(read_verified_private_file_in_subdir(&state, "endpoints", "mcp-sym.json").is_err());

        // Special mode bits (sticky/setgid/setuid) are rejected on both directories and files.
        let mut checked_file_modes = 0usize;
        for special_file_mode in [0o1600, 0o2600, 0o4600] {
            std::fs::set_permissions(&ep, std::fs::Permissions::from_mode(special_file_mode))
                .unwrap();
            let actual_bits = std::fs::metadata(&ep).unwrap().permissions().mode() & 0o7777;
            if actual_bits == special_file_mode {
                checked_file_modes += 1;
                assert!(
                    read_verified_private_file_in_subdir(&state, "endpoints", "mcp-demo.json")
                        .is_err(),
                    "file mode {special_file_mode:o} must be rejected"
                );
                assert!(
                    read_and_unlink_private_file(&ep).is_err(),
                    "credential file mode {special_file_mode:o} must be rejected"
                );
                assert!(
                    ep.exists(),
                    "rejected {special_file_mode:o} file must not be unlinked"
                );
            }
        }
        assert!(
            checked_file_modes > 0,
            "at least one special file mode bit should be testable"
        );
        std::fs::set_permissions(&ep, std::fs::Permissions::from_mode(0o600)).unwrap();

        let mut checked_dir_modes = 0usize;
        for special_dir_mode in [0o1700, 0o2700, 0o4700] {
            std::fs::set_permissions(
                &endpoints,
                std::fs::Permissions::from_mode(special_dir_mode),
            )
            .unwrap();
            let actual_bits = std::fs::metadata(&endpoints).unwrap().permissions().mode() & 0o7777;
            if actual_bits == special_dir_mode {
                checked_dir_modes += 1;
                let res =
                    read_verified_private_file_in_subdir(&state, "endpoints", "mcp-demo.json");
                assert!(
                    res.is_err(),
                    "directory mode {special_dir_mode:o} must be rejected"
                );
                ensure_private_dir(&endpoints).unwrap();
                let tightened =
                    std::fs::metadata(&endpoints).unwrap().permissions().mode() & 0o7777;
                assert_eq!(
                    tightened, 0o700,
                    "ensure_private_dir must strip special bits from {special_dir_mode:o} to exact 0700"
                );
            }
        }
        assert!(
            checked_dir_modes > 0,
            "at least one special directory mode bit should be testable"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_0600_fifo_immediately_without_blocking() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::{Duration, Instant};

        let base = test_temp_dir("fifo-nonblock");
        let state = base.join("state");
        let endpoints = state.join("endpoints");
        std::fs::create_dir_all(&endpoints).unwrap();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&endpoints, std::fs::Permissions::from_mode(0o700)).unwrap();

        let mkfifo = |path: &Path| {
            let status = std::process::Command::new("mkfifo")
                .args(["-m", "0600"])
                .arg(path)
                .status()
                .expect("spawn mkfifo");
            assert!(status.success(), "mkfifo failed for {}", path.display());
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        };

        // 1. `--headers-file` path (`read_and_unlink_private_file`) rejects a 0600 FIFO without
        // blocking or unlinking it.
        let hdr_fifo = base.join("headers.fifo");
        mkfifo(&hdr_fifo);
        let started = Instant::now();
        let err = read_and_unlink_private_file(&hdr_fifo).unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "FIFO open must not block, took {:?}",
            started.elapsed()
        );
        assert!(
            matches!(err, Error::Io(ref io) if io.kind() == std::io::ErrorKind::InvalidInput),
            "expected InvalidInput for FIFO, got: {err:?}"
        );
        assert!(hdr_fifo.exists(), "rejected FIFO must not be unlinked");

        // 2. Endpoint verification path (`read_verified_private_file_in_subdir`) rejects a 0600
        // FIFO without blocking.
        let ep_fifo = endpoints.join("mcp-fifo.json");
        mkfifo(&ep_fifo);
        let started = Instant::now();
        let err =
            read_verified_private_file_in_subdir(&state, "endpoints", "mcp-fifo.json").unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "endpoint FIFO verification must not block, took {:?}",
            started.elapsed()
        );
        assert!(
            matches!(err, Error::Io(ref io) if io.kind() == std::io::ErrorKind::InvalidInput),
            "expected InvalidInput for endpoint FIFO, got: {err:?}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(not(unix))]
    #[test]
    fn non_unix_private_fs_fails_closed() {
        let base = test_temp_dir("non-unix-fail-closed");
        for err in [
            ensure_private_dir(&base).unwrap_err(),
            create_private_file_in_subdir(&base, "headers", "h.json", |_| Ok(())).unwrap_err(),
            write_private_file_atomic(&base.join("ep.json"), b"{}").unwrap_err(),
            read_and_unlink_private_file(&base.join("headers.json")).unwrap_err(),
            read_verified_private_file_in_subdir(&base, "endpoints", "ep.json").unwrap_err(),
        ] {
            assert!(
                matches!(err, Error::Io(ref io) if io.kind() == std::io::ErrorKind::Unsupported),
                "expected Unsupported fail-closed error, got: {err:?}"
            );
        }
        assert!(
            !base.exists(),
            "fail-closed non-Unix operations must not create directories or files"
        );
    }
}
