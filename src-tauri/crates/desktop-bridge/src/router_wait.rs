//! Event-driven waiting helpers for the Unix IPC router.
use std::{
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    path::Path,
    time::{Duration, Instant},
};

pub(super) struct WakeRx(OwnedFd);

#[derive(Clone)]
pub(super) struct WakeTx(std::sync::Arc<OwnedFd>);

fn set_cloexec_nonblock(fd: RawFd) -> Result<(), String> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err("无法配置 IPC 唤醒管道 FD_CLOEXEC".into());
    }
    let status = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if status < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, status | libc::O_NONBLOCK) } < 0 {
        return Err("无法配置 IPC 唤醒管道 O_NONBLOCK".into());
    }
    Ok(())
}

pub(super) fn wake_pipe() -> Result<(WakeRx, WakeTx), String> {
    let mut fds = [-1; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err("无法创建 IPC 唤醒管道".into());
    }
    let rx = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let tx = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    set_cloexec_nonblock(rx.as_raw_fd())?;
    set_cloexec_nonblock(tx.as_raw_fd())?;
    Ok((WakeRx(rx), WakeTx(std::sync::Arc::new(tx))))
}

impl WakeTx {
    pub(super) fn notify(&self) {
        let byte: u8 = 1;
        let _ = unsafe { libc::write(self.0.as_raw_fd(), &byte as *const u8 as *const libc::c_void, 1) };
    }
}

impl WakeRx {
    pub(super) fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }

    pub(super) fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            let n = unsafe {
                libc::read(
                    self.0.as_raw_fd(),
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                )
            };
            if n <= 0 {
                break;
            }
        }
    }
}

pub(super) fn next_poll_timeout_ms(
    next_deadline: Option<Instant>,
    now: Instant,
    clients_empty: bool,
    last_connected: Instant,
    has_keeper: bool,
) -> libc::c_int {
    if let Some(deadline) = next_deadline {
        return deadline
            .saturating_duration_since(now)
            .as_millis()
            .clamp(1, 60_000) as libc::c_int;
    }
    if !clients_empty {
        return -1;
    }
    let idle_remaining = Duration::from_secs(30).saturating_sub(now.saturating_duration_since(last_connected));
    if has_keeper {
        if idle_remaining > Duration::ZERO {
            idle_remaining.as_millis().clamp(1, 15_000) as libc::c_int
        } else {
            15_000
        }
    } else {
        idle_remaining.as_millis().clamp(1, 30_000) as libc::c_int
    }
}

pub(super) fn keeper_status_alive(path: &Path) -> bool {
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return false;
    };
    value["serviceRunning"] == true
        && value["pid"].as_i64().is_some_and(|pid| {
            pid > 1 && pid <= i32::MAX as i64 && unsafe { libc::kill(pid as i32, 0) } == 0
        })
}

pub(super) fn keeper_alive(keeper: Option<i32>, keeper_status: Option<&Path>) -> bool {
    keeper.is_some_and(|pid| unsafe { libc::kill(pid, 0) } == 0)
        || keeper_status.is_some_and(keeper_status_alive)
}

pub(super) fn poll_wait(listener_fd: RawFd, wake_fd: RawFd, timeout_ms: libc::c_int) {
    let mut pfds = [
        libc::pollfd {
            fd: listener_fd,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: wake_fd,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let _ = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms) };
}
