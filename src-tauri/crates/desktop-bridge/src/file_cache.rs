//! Bounded, stat-validated JSON file cache so hot list/status RPCs never
//! re-read and re-parse unchanged multi-megabyte desktop state files.
use serde_json::Value;
use std::{
    collections::HashMap,
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::UNIX_EPOCH,
};

const MAX_ENTRIES: usize = 512;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileStamp {
    pub len: u64,
    pub mtime_nanos: u128,
    pub ino: u64,
}

impl FileStamp {
    pub(crate) fn of(meta: &fs::Metadata) -> Self {
        let mtime_nanos = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        #[cfg(unix)]
        let ino = {
            use std::os::unix::fs::MetadataExt;
            meta.ino()
        };
        #[cfg(not(unix))]
        let ino = 0;
        Self {
            len: meta.len(),
            mtime_nanos,
            ino,
        }
    }
}

struct Entry {
    stamp: FileStamp,
    max_bytes: u64,
    value: Arc<Value>,
    seq: u64,
}

#[derive(Default)]
struct Cache {
    seq: u64,
    items: HashMap<PathBuf, Entry>,
}

fn store() -> &'static Mutex<Cache> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Cache::default()))
}

pub(crate) fn json(path: &Path, max_bytes: u64) -> Option<Arc<Value>> {
    let meta = fs::metadata(path).ok()?;
    if meta.len() > max_bytes {
        return None;
    }
    let stamp = FileStamp::of(&meta);
    if let Ok(mut guard) = store().lock() {
        guard.seq = guard.seq.wrapping_add(1);
        let seq = guard.seq;
        if let Some(entry) = guard.items.get_mut(path) {
            if entry.stamp == stamp && entry.max_bytes >= max_bytes {
                entry.seq = seq;
                return Some(entry.value.clone());
            }
        }
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    File::open(path)
        .ok()?
        .take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > max_bytes {
        return None;
    }
    let parsed: Arc<Value> = Arc::new(serde_json::from_slice(&bytes).ok()?);
    if let Ok(mut guard) = store().lock() {
        guard.seq = guard.seq.wrapping_add(1);
        let seq = guard.seq;
        if !guard.items.contains_key(path) && guard.items.len() >= MAX_ENTRIES {
            if let Some(oldest) = guard
                .items
                .iter()
                .min_by_key(|(_, e)| e.seq)
                .map(|(k, _)| k.clone())
            {
                guard.items.remove(&oldest);
            }
        }
        guard.items.insert(
            path.to_path_buf(),
            Entry {
                stamp,
                max_bytes,
                value: parsed.clone(),
                seq,
            },
        );
    }
    Some(parsed)
}
