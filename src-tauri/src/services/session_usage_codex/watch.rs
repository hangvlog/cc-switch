use super::{
    build_rollout_index, codex_rollout_file, leading_thread_id_from_filename,
    thread_id_from_filename, RolloutIndex,
};
use std::collections::BTreeSet;
use std::ffi::{c_char, c_void, CStr, CString, OsStr};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const FULL_INTERVAL: Duration = Duration::from_secs(3600);
const MAX_CHANGES: usize = 1024;

#[derive(Default)]
struct Changes {
    full: bool,
    paths: BTreeSet<PathBuf>,
}

extern "C" {
    fn codex_watch_create(root: *const c_char, data: *const c_void) -> *mut c_void;
    fn codex_watch_stop(stream: *mut c_void);
}
type Inbox = Mutex<Changes>;

#[no_mangle]
unsafe extern "C" fn codex_watch_retain(data: *const c_void) -> *const c_void {
    Arc::increment_strong_count(data.cast::<Inbox>());
    data
}
#[no_mangle]
unsafe extern "C" fn codex_watch_release(data: *const c_void) {
    Arc::decrement_strong_count(data.cast::<Inbox>());
}
#[no_mangle]
unsafe extern "C" fn codex_changed(data: *const c_void, path: *const c_char, full: bool) {
    let mut changes = (&*data.cast::<Inbox>())
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if full || changes.paths.len() >= MAX_CHANGES {
        changes.full = true;
        changes.paths.clear();
    } else if !changes.full && !path.is_null() {
        let path = Path::new(OsStr::from_bytes(CStr::from_ptr(path).to_bytes()));
        if codex_rollout_file::is_rollout_file(path) {
            changes.paths.insert(path.to_owned());
        }
    }
}

pub(super) struct Watch {
    stream: *mut c_void,
    inbox: Arc<Inbox>,
    pub root: PathBuf,
    canonical: PathBuf,
    pub index: RolloutIndex,
    retry: BTreeSet<PathBuf>,
    last_full: Option<Instant>,
}
// Owned by the serialized scanner. The dispatch callback uses only its retained Arc.
unsafe impl Send for Watch {}
impl Drop for Watch {
    fn drop(&mut self) {
        unsafe { codex_watch_stop(self.stream) }
    }
}

impl Watch {
    pub fn start(root: &Path) -> Option<Self> {
        let canonical = root.canonicalize().ok()?;
        for name in ["sessions", "archived_sessions"] {
            if root.join(name).is_symlink() {
                return None;
            }
        }
        let path = CString::new(canonical.as_os_str().as_bytes()).ok()?;
        let inbox = Arc::new(Inbox::default());
        let stream = unsafe { codex_watch_create(path.as_ptr(), Arc::as_ptr(&inbox).cast()) };
        if stream.is_null() {
            return None;
        }
        Some(Self {
            stream,
            inbox,
            root: root.to_owned(),
            canonical,
            index: RolloutIndex::new(),
            retry: BTreeSet::new(),
            last_full: None,
        })
    }

    pub fn invalidate(&mut self) {
        self.last_full = None;
    }

    pub fn select(&mut self) -> (Vec<PathBuf>, bool) {
        // Drain before inspecting the filesystem so writes racing this scan survive for the next pass.
        let changes = std::mem::take(&mut *self.inbox.lock().unwrap_or_else(|e| e.into_inner()));
        if changes.full
            || self
                .last_full
                .is_none_or(|at| at.elapsed() >= FULL_INTERVAL)
        {
            return self.full();
        }
        let mut selected = std::mem::take(&mut self.retry);
        for event in changes.paths {
            let Ok(relative) = event.strip_prefix(&self.canonical) else {
                return self.full();
            };
            let depth = relative.components().count();
            if !(relative.starts_with("sessions") && (2..=5).contains(&depth)
                || relative.starts_with("archived_sessions") && depth == 2)
            {
                continue;
            }
            let path = self.root.join(relative);
            let plain = codex_rollout_file::logical_path(&path);
            let Some(compressed) = codex_rollout_file::sibling(&plain) else {
                continue;
            };
            for candidate in [&plain, &compressed] {
                selected.remove(candidate);
                self.remove(candidate);
            }
            // Missing is normal after a rename. Other I/O errors need a retry.
            for candidate in [plain, compressed] {
                match std::fs::metadata(&candidate) {
                    Ok(meta) if meta.is_file() => {
                        self.insert(&candidate);
                        selected.insert(candidate);
                        break;
                    }
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => return self.full(),
                    _ => {}
                }
            }
        }
        (selected.into_iter().collect(), false)
    }

    fn full(&mut self) -> (Vec<PathBuf>, bool) {
        let (files, covered) = super::inventory(&self.root);
        self.index = build_rollout_index(&files);
        self.retry.clear();
        self.last_full = covered.then(Instant::now);
        (files, true)
    }

    pub fn retry(&mut self, path: &Path) {
        self.retry.insert(path.to_owned());
    }

    fn remove(&mut self, path: &Path) {
        for id in [
            thread_id_from_filename(path),
            leading_thread_id_from_filename(path),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(paths) = self.index.get_mut(&id) {
                paths.retain(|p| p != path);
                if paths.is_empty() {
                    self.index.remove(&id);
                }
            }
        }
    }
    fn insert(&mut self, path: &Path) {
        for id in [
            thread_id_from_filename(path),
            leading_thread_id_from_filename(path),
        ]
        .into_iter()
        .flatten()
        {
            let paths = self.index.entry(id).or_default();
            if let Err(i) = paths.binary_search_by(|p| p.as_path().cmp(path)) {
                paths.insert(i, path.to_owned());
            }
        }
    }
}
