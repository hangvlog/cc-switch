//! User-only Unix socket and single-engine lock.
use super::transport::check_private;
use std::{
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        io::AsRawFd,
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
};
pub type Stream = std::os::unix::net::UnixStream;
pub type Listener = std::os::unix::net::UnixListener;
pub type CleanupToken = (PathBuf, u64);

#[derive(Debug)]
pub enum BindError {
    Busy(String),
    Fatal(String),
}

fn open_lock(home: &Path) -> Result<(PathBuf, std::fs::File), BindError> {
    let socket = super::socket_path(home);
    let directory = socket
        .parent()
        .ok_or_else(|| BindError::Fatal("通道路径无效".into()))?;
    if !directory.exists() {
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(directory)
            .map_err(|e| BindError::Fatal(e.to_string()))?;
    }
    check_private(directory, true).map_err(BindError::Fatal)?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(directory.join("engine.lock"))
        .map_err(|e| BindError::Fatal(e.to_string()))?;
    Ok((socket, lock))
}

fn finish_bind(
    socket: PathBuf,
    lock: std::fs::File,
) -> Result<(std::os::unix::net::UnixListener, std::fs::File, CleanupToken), BindError> {
    if socket.exists() {
        check_private(&socket, false).map_err(BindError::Fatal)?;
        std::fs::remove_file(&socket).map_err(|e| BindError::Fatal(e.to_string()))?;
    }
    let listener = std::os::unix::net::UnixListener::bind(&socket)
        .map_err(|e| BindError::Fatal(e.to_string()))?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| BindError::Fatal(e.to_string()))?;
    let inode = std::fs::symlink_metadata(&socket)
        .map_err(|e| BindError::Fatal(e.to_string()))?
        .ino();
    Ok((listener, lock, (socket, inode)))
}

pub fn bind(
    home: &Path,
) -> Result<(std::os::unix::net::UnixListener, std::fs::File, CleanupToken), BindError> {
    let (socket, lock) = open_lock(home)?;
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
            return Err(BindError::Busy("另一个引擎已持有通道".into()));
        }
        return Err(BindError::Fatal(err.to_string()));
    }
    finish_bind(socket, lock)
}

/// Block in the kernel until the previous engine releases `engine.lock`, then bind `engine.sock`.
pub fn bind_blocking(
    home: &Path,
    shutdown: &AtomicBool,
) -> Result<Option<(std::os::unix::net::UnixListener, std::fs::File, CleanupToken)>, String> {
    let (socket, lock) = open_lock(home).map_err(|e| match e {
        BindError::Busy(m) | BindError::Fatal(m) => m,
    })?;
    loop {
        if shutdown.load(Ordering::Acquire) {
            return Ok(None);
        }
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } == 0 {
            break;
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return Err(err.to_string());
    }
    if shutdown.load(Ordering::Acquire) {
        return Ok(None);
    }
    finish_bind(socket, lock).map(Some).map_err(|e| match e {
        BindError::Busy(m) | BindError::Fatal(m) => m,
    })
}

pub fn fallback(command: &mut Command) -> i32 {
    let _ = command.exec();
    2
}

pub fn cleanup(token: &CleanupToken) {
    let (path, inode) = token;
    if std::fs::symlink_metadata(path).is_ok_and(|meta| meta.ino() == *inode) {
        let _ = std::fs::remove_file(path);
    }
}
