use super::router::*;
use serde_json::json;
use std::{os::unix::net::UnixStream, sync::{Arc,Mutex}};
pub(crate) fn test_routing(
    client: UnixStream,
    owner: UnixStream,
    peer: &mut UnixStream,
    target: &mut UnixStream,
) {
    let mut state = State::default();
    state.clients.insert(
        "phone".into(),
        Client {
            pid: None,
            writer: Arc::new(Mutex::new(client)),
        },
    );
    state.clients.insert(
        "desktop".into(),
        Client {
            pid: None,
            writer: Arc::new(Mutex::new(owner)),
        },
    );
    deliver(route(
        &mut state,
        "phone",
        json!({"type":"request","requestId":"original","method":"thread-owner-discovery","version":1,"params":{"conversationId":"test"}}),
    ));
    let discovery = read(target).unwrap();
    assert_eq!(discovery["type"], "client-discovery-request");
    let route_id = discovery["requestId"].clone();
    deliver(route(
        &mut state,
        "desktop",
        json!({"type":"client-discovery-response","requestId":route_id,"response":{"canHandle":true}}),
    ));
    let request = read(target).unwrap();
    assert_eq!(request["requestId"], route_id);
    assert_eq!(request["sourceClientId"], "phone");
    assert!(route(
        &mut state,
        "phone",
        json!({"type":"response","requestId":route_id,"resultType":"success"})
    )
    .is_empty());
    deliver(route(
        &mut state,
        "desktop",
        json!({"type":"response","requestId":route_id,"resultType":"success","result":{"ok":true}}),
    ));
    let reply = read(peer).unwrap();
    assert_eq!(reply["requestId"], "original");
    assert_eq!(reply["handledByClientId"], "desktop");
    deliver(route(
        &mut state,
        "desktop",
        json!({"type":"broadcast","method":"thread-read-state-changed","version":3,"targetClientIds":["phone"],"params":{"hasUnreadTurn":false}}),
    ));
    let changed = read(peer).unwrap();
    assert_eq!(changed["sourceClientId"], "desktop");
    assert_eq!(changed["version"], 3);
    assert!(state.pending.is_empty());
}

#[test]
fn background_maintenance_preserves_an_existing_listener() {
    use std::os::unix::{net::UnixListener,fs::MetadataExt};
    let home=tempfile::tempdir().unwrap();
    std::fs::create_dir(home.path().join("ipc")).unwrap();
    let path=home.path().join("ipc/ipc.sock");
    let listener=UnixListener::bind(&path).unwrap();
    let inode=std::fs::metadata(&path).unwrap().ino();
    crate::router_launch::maintain(home.path(),std::path::Path::new("/missing-executable")).unwrap();
    assert_eq!(std::fs::metadata(&path).unwrap().ino(),inode);
    assert!(listener.accept().is_ok());
}

#[test]
fn background_maintenance_skips_probe_connect_for_live_clawkit_router() {
    use std::os::unix::{fs::MetadataExt, net::UnixListener};
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("ipc");
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("ipc.sock");
    let listener = UnixListener::bind(&path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let inode = std::fs::metadata(&path).unwrap().ino();
    std::fs::write(
        dir.join("clawkit-router.json"),
        json!({"pid": std::process::id(), "inode": inode, "version": 1}).to_string(),
    )
    .unwrap();
    crate::router_launch::maintain(home.path(), std::path::Path::new("/missing-executable"))
        .unwrap();
    assert!(listener.accept().is_err());
}

#[test]
fn poll_timeout_blocks_indefinitely_when_connected_and_idle() {
    use std::time::{Duration, Instant};
    let now = Instant::now();
    assert_eq!(
        crate::router_wait::next_poll_timeout_ms(None, now, false, now, true),
        -1
    );
    assert_eq!(
        crate::router_wait::next_poll_timeout_ms(
            Some(now + Duration::from_millis(250)),
            now,
            false,
            now,
            true
        ),
        250
    );
    assert_eq!(
        crate::router_wait::next_poll_timeout_ms(None, now, true, now - Duration::from_secs(40), true),
        15_000
    );
    let rem = crate::router_wait::next_poll_timeout_ms(None, now, true, now, false);
    assert!((29_000..=30_000).contains(&rem));
}

#[test]
fn wake_pipe_unblocks_poll_wait_immediately() {
    use std::{
        os::{fd::AsRawFd, unix::net::UnixListener},
        time::{Duration, Instant},
    };
    let dir = tempfile::tempdir().unwrap();
    let listener = UnixListener::bind(dir.path().join("ipc.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let (rx, tx) = crate::router_wait::wake_pipe().unwrap();
    let started = Instant::now();
    let sender = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(25));
        tx.notify();
    });
    crate::router_wait::poll_wait(listener.as_raw_fd(), rx.as_raw_fd(), 5_000);
    sender.join().unwrap();
    rx.drain();
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[test]
fn detach_session_places_child_in_own_session_and_process_group() {
    let mut cmd = std::process::Command::new("/bin/sleep");
    cmd.arg("5");
    crate::router_launch::detach_session(&mut cmd);
    let mut child = cmd.spawn().unwrap();
    let pid = child.id() as libc::pid_t;
    let my_pgid = unsafe { libc::getpgid(0) };
    let child_pgid = unsafe { libc::getpgid(pid) };
    let child_sid = unsafe { libc::getsid(pid) };
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(child_pgid, pid);
    assert_eq!(child_sid, pid);
    assert_ne!(child_pgid, my_pgid);
}

#[test]
fn keeper_status_tracks_reloaded_service_pid_after_original_keeper_exits() {
    let dir = tempfile::tempdir().unwrap();
    let status = dir.path().join("service-status.json");
    let live_pid = std::process::id() as i32;
    let dead_pid = i32::MAX - 1;
    std::fs::write(
        &status,
        json!({"pid": live_pid, "serviceRunning": true}).to_string(),
    )
    .unwrap();
    assert!(crate::router_wait::keeper_status_alive(&status));
    assert!(crate::router_wait::keeper_alive(Some(dead_pid), Some(&status)));

    std::fs::write(
        &status,
        json!({"pid": live_pid, "serviceRunning": false}).to_string(),
    )
    .unwrap();
    assert!(!crate::router_wait::keeper_status_alive(&status));
    assert!(!crate::router_wait::keeper_alive(Some(dead_pid), Some(&status)));
    assert!(crate::router_wait::keeper_alive(Some(live_pid), Some(&status)));
}
