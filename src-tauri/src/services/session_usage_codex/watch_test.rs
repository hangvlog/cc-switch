use super::*;
use std::time::{Duration, Instant};

#[test]
#[serial_test::serial]
fn background_scan_tracks_old_appends_archive_and_deferred() -> Result<(), AppError> {
    let temp = tempdir().unwrap();
    let old = temp.path().join("sessions/2024/01/02");
    let archive = temp.path().join("archived_sessions");
    fs::create_dir_all(&old).unwrap();
    fs::create_dir(&archive).unwrap();
    let parent = rollout_path(&old, PARENT_ID);
    write_jsonl(
        &parent,
        &[
            session_meta(PARENT_ID),
            turn_context(),
            token_count(100, 0, 10),
        ],
    );
    for i in 0..150 {
        fs::write(old.join(format!("rollout-empty-{i}.jsonl")), "").unwrap();
    }
    let mut watch = watch::Watch::start(temp.path()).expect("start FSEvents");
    let scan = |watch: &mut watch::Watch, db: &Database| {
        let (files, full) = watch.select();
        let mut retry = Vec::new();
        let result = sync_selected(db, &files, &watch.index, |p| retry.push(p.to_owned())).unwrap();
        for path in retry {
            watch.retry(&path);
        }
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        (full, result)
    };
    let db = Database::memory()?;
    let (full, first) = scan(&mut watch, &db);
    assert!(full);
    assert_eq!((first.files_scanned, first.imported), (151, 1));
    // Allow file creation before stream startup to coalesce on macOS.
    std::thread::sleep(Duration::from_secs(1));
    scan(&mut watch, &db);
    append_jsonl(&parent, token_count_at(250, 0, 30, "2026-07-10T03:01:02Z"));
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let (full, step) = scan(&mut watch, &db);
        if step.imported > 0 {
            assert!(!full);
            assert_eq!((step.files_scanned, step.imported), (1, 1));
            break;
        }
        assert!(Instant::now() < deadline, "append event not delivered");
        std::thread::sleep(Duration::from_millis(100));
    }
    let archived = archive.join(parent.file_name().unwrap());
    fs::rename(&parent, &archived).unwrap();
    let child_id = "00000000-0000-4000-8000-000000000222";
    let child = rollout_path(&old, child_id);
    write_jsonl(&child, &[turn_context(), token_count(10, 0, 1)]);
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let (_, step) = scan(&mut watch, &db);
        if step.deferred_files == 1 && watch.index.get(PARENT_ID) == Some(&vec![archived.clone()]) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "archive or deferred event not delivered"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    let (_, retry) = scan(&mut watch, &db);
    assert_eq!((retry.files_scanned, retry.deferred_files), (1, 1));
    write_jsonl(
        &child,
        &[
            session_meta(child_id),
            turn_context(),
            token_count(10, 0, 1),
        ],
    );
    let (_, fixed) = scan(&mut watch, &db);
    assert_eq!((fixed.imported, fixed.deferred_files), (1, 0));
    let reference = Database::memory()?;
    let all = collect_codex_session_files(temp.path());
    sync_selected(&reference, &all, &build_rollout_index(&all), |_| {})?;
    assert_eq!(codex_usage_rows(&db)?, codex_usage_rows(&reference)?);
    assert_eq!(codex_usage_rows(&db)?.len(), 3);
    watch.invalidate();
    let (full, check) = scan(&mut watch, &db);
    assert!(full);
    assert_eq!((check.files_scanned, check.imported), (152, 0));
    let compressed = codex_rollout_file::sibling(&archived).unwrap();
    let compressed_bytes = zstd::stream::encode_all(fs::File::open(&archived).unwrap(), 1).unwrap();
    fs::write(&compressed, compressed_bytes).unwrap();
    fs::remove_file(&archived).unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let (_, changed) = scan(&mut watch, &db);
        assert_eq!(changed.imported, 0);
        if watch.index.get(PARENT_ID) == Some(&vec![compressed.clone()]) {
            break;
        }
        assert!(Instant::now() < deadline, "compressed sibling not selected");
        std::thread::sleep(Duration::from_millis(100));
    }
    // Writes made outside the tree to a symlink target are not reported by FSEvents.
    let linked = tempdir().unwrap();
    let redirected = old.join("linked.jsonl");
    fs::write(linked.path().join("outside"), "").unwrap();
    std::os::unix::fs::symlink(linked.path().join("outside"), &redirected).unwrap();
    watch.invalidate();
    assert!(scan(&mut watch, &db).0);
    assert!(scan(&mut watch, &db).0);
    assert_eq!(codex_usage_rows(&db)?, codex_usage_rows(&reference)?);
    Ok(())
}
