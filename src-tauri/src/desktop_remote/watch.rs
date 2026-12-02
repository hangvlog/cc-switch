//! Event-driven macOS directory change watcher (kqueue EVFILT_VNODE) for remote service control files.
use std::{
    ffi::CString,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::ffi::OsStrExt,
    },
    path::Path,
    ptr,
    time::Duration,
};
use tokio::io::{unix::AsyncFd, Interest};

pub(super) struct DirWatcher {
    kq: AsyncFd<OwnedFd>,
    _dir: OwnedFd,
}

impl DirWatcher {
    pub(super) fn new(dir: &Path) -> Result<Self, String> {
        let c_path = CString::new(dir.as_os_str().as_bytes()).map_err(|_| "目录路径无效")?;
        let dir_raw = unsafe { libc::open(c_path.as_ptr(), libc::O_EVTONLY | libc::O_CLOEXEC) };
        if dir_raw < 0 {
            return Err("无法打开目录事件句柄".into());
        }
        let dir_fd = unsafe { OwnedFd::from_raw_fd(dir_raw) };

        let kq_raw = unsafe { libc::kqueue() };
        if kq_raw < 0 {
            return Err("无法创建 kqueue".into());
        }
        let kq_fd = unsafe { OwnedFd::from_raw_fd(kq_raw) };
        let fd_flags = unsafe { libc::fcntl(kq_fd.as_raw_fd(), libc::F_GETFD) };
        if fd_flags < 0
            || unsafe { libc::fcntl(kq_fd.as_raw_fd(), libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) }
                < 0
        {
            return Err("无法配置 kqueue FD_CLOEXEC".into());
        }

        let change = libc::kevent {
            ident: dir_fd.as_raw_fd() as libc::uintptr_t,
            filter: libc::EVFILT_VNODE,
            flags: libc::EV_ADD | libc::EV_ENABLE | libc::EV_CLEAR,
            fflags: libc::NOTE_WRITE | libc::NOTE_RENAME | libc::NOTE_DELETE | libc::NOTE_EXTEND,
            data: 0,
            udata: ptr::null_mut(),
        };
        let rc = unsafe {
            libc::kevent(
                kq_fd.as_raw_fd(),
                &change,
                1,
                ptr::null_mut(),
                0,
                ptr::null(),
            )
        };
        if rc < 0 {
            return Err("无法注册目录事件监听".into());
        }
        let kq = AsyncFd::with_interest(kq_fd, Interest::READABLE)
            .map_err(|_| "无法绑定异步目录监听".to_string())?;
        Ok(Self { kq, _dir: dir_fd })
    }

    pub(super) async fn changed(&self) -> Result<(), ()> {
        let mut guard = self.kq.readable().await.map_err(|_| ())?;
        self.drain();
        guard.clear_ready();
        Ok(())
    }

    fn drain(&self) {
        let zero = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let mut ev = libc::kevent {
            ident: 0,
            filter: 0,
            flags: 0,
            fflags: 0,
            data: 0,
            udata: ptr::null_mut(),
        };
        loop {
            let n = unsafe {
                libc::kevent(
                    self.kq.as_raw_fd(),
                    ptr::null(),
                    0,
                    &mut ev,
                    1,
                    &zero,
                )
            };
            if n <= 0 {
                break;
            }
        }
    }
}

pub(super) async fn wait_or_sleep(watcher: Option<&DirWatcher>, fallback: Duration) {
    if let Some(watcher) = watcher {
        if watcher.changed().await.is_ok() {
            return;
        }
    }
    tokio::time::sleep(fallback).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn detects_atomic_rename_without_polling() {
        let dir = tempfile::tempdir().unwrap();
        let watcher = DirWatcher::new(dir.path()).unwrap();
        let target = dir.path().join("enabled.json");
        let tmp = dir.path().join("enabled.tmp");
        let writer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            std::fs::write(&tmp, b"false").unwrap();
            std::fs::rename(&tmp, &target).unwrap();
        });
        tokio::time::timeout(Duration::from_secs(2), watcher.changed())
            .await
            .expect("watcher should wake promptly")
            .unwrap();
        writer.await.unwrap();
    }
}
