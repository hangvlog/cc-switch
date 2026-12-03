//! Release unused allocator pages after a burst without polling an idle relay.
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub fn release_unused_pages() {
    extern "C" {
        fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
    }
    // Darwin documents NULL and zero as best-effort relief for all zones.
    unsafe { malloc_zone_pressure_relief(std::ptr::null_mut(), 0) };
}

const BURST_BYTES: usize = 2 * 1024 * 1024;
const QUIET: Duration = Duration::from_secs(2);
const MIN_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(crate) struct RelayActivity {
    bytes: usize,
    last_message: Option<Instant>,
    last_release: Option<Instant>,
    scheduled: bool,
}

impl RelayActivity {
    pub(crate) fn record(shared: &Arc<Mutex<Self>>, bytes: usize) {
        let mut activity = shared.lock().unwrap_or_else(|e| e.into_inner());
        activity.bytes = activity.bytes.saturating_add(bytes);
        activity.last_message = Some(Instant::now());
        if activity.scheduled || activity.bytes < BURST_BYTES {
            return;
        }
        activity.scheduled = true;
        drop(activity);
        let state = Arc::clone(shared);
        if std::thread::Builder::new()
            .name("clawkit-heap-idle".into())
            .spawn(move || Self::when_idle(state))
            .is_err()
        {
            shared.lock().unwrap_or_else(|e| e.into_inner()).scheduled = false;
        }
    }

    fn when_idle(shared: Arc<Mutex<Self>>) {
        loop {
            let mut state = shared.lock().unwrap_or_else(|e| e.into_inner());
            let quiet = state.last_message.unwrap() + QUIET;
            let deadline = state
                .last_release
                .map_or(quiet, |t| quiet.max(t + MIN_INTERVAL));
            let now = Instant::now();
            if now >= deadline {
                state.scheduled = false;
                state.last_release = Some(now);
                state.bytes = 0;
                drop(state);
                release_unused_pages();
                return;
            }
            drop(state);
            std::thread::sleep(deadline - now);
        }
    }
}
