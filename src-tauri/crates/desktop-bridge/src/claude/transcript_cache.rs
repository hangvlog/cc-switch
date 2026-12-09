//! Stat-validated index of `~/.claude/projects/*/*.jsonl` so listing hundreds
//! of sessions never falls back to O(sessions * project_dirs) directory walks.
use crate::file_cache::FileStamp;
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};

struct DirEntry {
    stamp: FileStamp,
    files: HashMap<String, PathBuf>,
}

struct RootIndex {
    root_stamp: Option<FileStamp>,
    dirs: HashMap<PathBuf, DirEntry>,
    /// `Some(path)` = unique match; `None` = duplicate across multiple project dirs.
    unique: Arc<HashMap<String, Option<PathBuf>>>,
}

fn cache() -> &'static Mutex<HashMap<PathBuf, RootIndex>> {
    static INDEX: OnceLock<Mutex<HashMap<PathBuf, RootIndex>>> = OnceLock::new();
    INDEX.get_or_init(|| Mutex::new(HashMap::new()))
}

fn scan_project_dir(dir: &Path) -> HashMap<String, PathBuf> {
    let mut files = HashMap::new();
    let Ok(entries) = fs::read_dir(dir) else { return files };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
        let Some(stem) = name.strip_suffix(".jsonl") else { continue };
        if super::index::is_uuid(stem) {
            files.insert(stem.to_owned(), path);
        }
    }
    files
}

fn rebuild_unique(dirs: &HashMap<PathBuf, DirEntry>) -> Arc<HashMap<String, Option<PathBuf>>> {
    let mut unique: HashMap<String, Option<PathBuf>> = HashMap::new();
    for entry in dirs.values() {
        for (id, path) in &entry.files {
            unique
                .entry(id.clone())
                .and_modify(|slot| *slot = None)
                .or_insert_with(|| Some(path.clone()));
        }
    }
    Arc::new(unique)
}

/// Refresh `~/.claude/projects/*` once (re-scanning only directories whose mtime changed)
/// and return an O(1) lookup table for the entire listing pass.
pub(super) fn snapshot(projects_dir: &Path) -> Arc<HashMap<String, Option<PathBuf>>> {
    let root_stamp = fs::metadata(projects_dir).ok().map(|m| FileStamp::of(&m));
    let Ok(mut guard) = cache().lock() else {
        return Arc::new(HashMap::new());
    };
    if guard.len() > 8 && !guard.contains_key(projects_dir) {
        guard.clear();
    }
    let root = guard.entry(projects_dir.to_path_buf()).or_insert_with(|| RootIndex {
        root_stamp: None,
        dirs: HashMap::new(),
        unique: Arc::new(HashMap::new()),
    });
    let mut changed = false;
    if root.root_stamp != root_stamp {
        let mut live_dirs = HashMap::new();
        if let Ok(entries) = fs::read_dir(projects_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if let Ok(meta) = fs::metadata(&path) {
                    if meta.is_dir() {
                        let stamp = FileStamp::of(&meta);
                        if let Some(prev) = root.dirs.remove(&path) {
                            if prev.stamp == stamp {
                                live_dirs.insert(path, prev);
                                continue;
                            }
                        }
                        changed = true;
                        live_dirs.insert(path.clone(), DirEntry { stamp, files: scan_project_dir(&path) });
                    }
                }
            }
        }
        if !root.dirs.is_empty() {
            changed = true;
        }
        root.dirs = live_dirs;
        root.root_stamp = root_stamp;
    } else {
        for (path, entry) in root.dirs.iter_mut() {
            if let Ok(meta) = fs::metadata(path) {
                let stamp = FileStamp::of(&meta);
                if entry.stamp != stamp {
                    entry.files = scan_project_dir(path);
                    entry.stamp = stamp;
                    changed = true;
                }
            }
        }
    }
    if changed {
        root.unique = rebuild_unique(&root.dirs);
    }
    root.unique.clone()
}

pub(super) fn lookup_unique(projects_dir: &Path, cli_id: &str) -> Option<PathBuf> {
    snapshot(projects_dir)
        .get(cli_id)
        .and_then(|v| v.clone())
        .filter(|p| p.is_file())
}
