//! Live index updates: the NTFS change journal for volumes we may open,
//! `ReadDirectoryChangesW` (via `notify`) for everything else.

use crate::index::{FILETIME_TO_UNIX_EPOCH, FileIndex, now_unix};
use crate::ntfs::{self, DirTree, UsnRecord};
use anyhow::{Result, bail};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How often the change journal is polled.
const JOURNAL_POLL: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChangeBatch {
    pub removed: Vec<String>,
    /// Created or modified paths.
    pub added: Vec<String>,
    /// Where the journal saw a path: volume, file reference, attributes. Used
    /// for folders this process may not look into.
    pub seen: HashMap<String, (char, u64, u32)>,
    /// Changes were lost; the roots must be indexed again.
    pub rescan: bool,
    /// Folders to compare with the disk again.
    pub refresh: Vec<PathBuf>,
}

type Callback = Arc<dyn Fn(ChangeBatch) + Send + Sync>;

/// Keeps an index current until dropped.
pub struct LiveUpdates {
    stop: Arc<AtomicBool>,
    _folders: Option<FileWatcher>,
    /// Volumes followed through the change journal.
    pub journaled: Vec<char>,
}

impl LiveUpdates {
    /// `callback` receives every batch and is expected to apply it to `index`.
    pub fn start(index: &Arc<FileIndex>, use_mft: bool, callback: Callback) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let mut trees = index.take_volumes();
        let mut folders: Vec<PathBuf> = Vec::new();
        let mut journaled = Vec::new();
        let mut following = Vec::new();
        for root in index.top_folders() {
            let letter = ntfs::volume_letter(&root.to_string_lossy()).filter(|&l| use_mft && ntfs::is_ntfs(l));
            let fresh = letter.and_then(|l| trees.iter().position(|t| t.letter == l)).map(|i| trees.swap_remove(i));
            // An index loaded from disk has no tree: read it now and replay
            // everything the journal still holds since the index was built.
            let (tree, since) = match (fresh, letter) {
                (Some(t), _) => (Some(t), 0),
                (None, Some(l)) => {
                    let s = index.stats();
                    let since = s.indexed_at.saturating_sub(s.index_duration_ms / 1000 + 2);
                    let mut tree = DirTree::scan(l).ok();
                    if let Some(t) = &mut tree {
                        t.journal.next_usn = 0;
                    }
                    (tree, since * 10_000_000 + FILETIME_TO_UNIX_EPOCH)
                }
                _ => (None, 0),
            };
            match tree {
                Some(tree) => {
                    journaled.push(tree.letter);
                    following.push((tree, since));
                }
                None => folders.push(root),
            }
        }
        index.reset_applied(&journaled);
        for (tree, since) in following {
            let (index, cb, stop) = (Arc::clone(index), Arc::clone(&callback), Arc::clone(&stop));
            std::thread::spawn(move || follow_journal(tree, since, &index, &cb, &stop));
        }
        let _folders = if folders.is_empty() { None } else { Some(FileWatcher::new(&folders, Arc::clone(&callback))?) };
        if index.is_stored() && !folders.is_empty() {
            // Nothing recorded what happened there since the index was stored.
            std::thread::spawn(move || callback(ChangeBatch { refresh: folders, ..Default::default() }));
        }
        Ok(Self { stop, _folders, journaled })
    }
}

impl Drop for LiveUpdates {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Does the journal still hold everything since `since`? Only when its oldest
/// record is older; Windows drops old records without notice.
fn reaches_back(oldest: Option<u64>, since: u64) -> bool {
    oldest.is_some_and(|t| t < since)
}

fn follow_journal(mut tree: DirTree, since: u64, index: &FileIndex, callback: &Callback, stop: &AtomicBool) {
    let letter = tree.letter;
    // Only an index loaded from disk has something to catch up with.
    let mut catching_up = since > 0;
    while !stop.load(Ordering::Relaxed) {
        let mut records = Vec::new();
        let (started, mut drained) = (now_unix(), false);
        let read = ntfs::Volume::open(letter).and_then(|vol| {
            // Drain everything pending on one handle.
            loop {
                let from = tree.journal.next_usn;
                let mut oldest = None;
                tree.journal.next_usn = vol.read_journal(tree.journal.id, from, |r| {
                    oldest.get_or_insert(r.timestamp);
                    if r.timestamp >= since {
                        records.push(r);
                    }
                })?;
                if std::mem::take(&mut catching_up) && !reaches_back(oldest, since) {
                    records.clear();
                    bail!("it does not reach back to the stored index");
                }
                drained = tree.journal.next_usn == from;
                if drained || records.len() > 50_000 {
                    return Ok(());
                }
            }
        });
        let batch = records_to_batch(&mut tree, &records);
        if !batch.added.is_empty() || !batch.removed.is_empty() {
            callback(batch);
        }
        if drained {
            index.note_applied(letter, started);
        }
        if let Err(e) = read {
            // Journal wrapped, deleted or recreated: start over.
            eprintln!("change journal lost, indexing again: {e:#}");
            callback(ChangeBatch { rescan: true, ..Default::default() });
            match index.take_volumes().into_iter().find(|t| t.letter == letter) {
                Some(t) => tree = t,
                None => return eprintln!("{letter}: live updates stopped"),
            }
        }
        std::thread::sleep(JOURNAL_POLL);
    }
}

/// Translate journal records to paths, updating the tree as folders move.
/// The consumer checks each path on disk, so only the set of paths matters.
pub fn records_to_batch(tree: &mut DirTree, records: &[UsnRecord]) -> ChangeBatch {
    let mut batch = ChangeBatch::default();
    let (mut removed, mut added) = (HashSet::new(), HashSet::new());
    for r in records {
        let deleted = r.reason & ntfs::USN_REASON_FILE_DELETE != 0;
        let renamed_away = r.reason & ntfs::USN_REASON_RENAME_OLD_NAME != 0
            && r.reason & ntfs::USN_REASON_RENAME_NEW_NAME == 0;
        if r.attributes & ntfs::FILE_ATTRIBUTE_DIRECTORY != 0 {
            if deleted {
                tree.dirs.remove(&(r.frn & ntfs::FRN_MASK));
            } else if !renamed_away {
                tree.insert(r);
            }
        }
        if ntfs::is_metafile(r.frn) {
            continue;
        }
        let Some(dir) = tree.path(r.parent_frn) else { continue };
        let path = format!("{dir}\\{}", r.name);
        if deleted || renamed_away {
            if removed.insert(path.clone()) {
                batch.removed.push(path);
            }
        } else {
            batch.seen.insert(path.clone(), (tree.letter, r.frn, r.attributes));
            if added.insert(path.clone()) {
                batch.added.push(path);
            }
        }
    }
    batch
}

/// Debounced watcher: batches events, fires callback with removed/added paths.
pub struct FileWatcher {
    _watcher: Mutex<RecommendedWatcher>,
}

impl FileWatcher {
    pub fn new<P: AsRef<Path>>(paths: &[P], callback: Callback) -> Result<Self> {
        let (tx, rx) = mpsc::channel::<notify::Result<Event>>();
        let mut watcher = RecommendedWatcher::new(
            move |res: notify::Result<Event>| {
                let _ = tx.send(res);
            },
            notify::Config::default().with_poll_interval(Duration::from_millis(500)),
        )?;

        for path in paths {
            // One missing folder must not stop the others.
            if let Err(e) = watcher.watch(path.as_ref(), RecursiveMode::Recursive) {
                eprintln!("{}: no live updates: {e}", path.as_ref().display());
            }
        }

        // drain thread with debounce
        std::thread::spawn(move || {
            let mut batch = ChangeBatch::default();
            let mut last = std::time::Instant::now();
            loop {
                match rx.recv_timeout(Duration::from_millis(200)) {
                    Ok(Ok(event)) => {
                        batch.rescan |= event.need_rescan();
                        for p in event.paths {
                            let s = p.to_string_lossy().replace('/', "\\");
                            match event.kind {
                                EventKind::Remove(_) => {
                                    if !batch.removed.contains(&s) {
                                        batch.removed.push(s);
                                    }
                                }
                                EventKind::Create(_) | EventKind::Modify(_) => {
                                    if !batch.added.contains(&s) {
                                        batch.added.push(s);
                                    }
                                }
                                _ => {}
                            }
                        }
                        last = std::time::Instant::now();
                    }
                    Ok(Err(_)) => {}
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if last.elapsed() >= Duration::from_millis(500) && batch != ChangeBatch::default() {
                            callback(std::mem::take(&mut batch));
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        });

        Ok(Self { _watcher: Mutex::new(watcher) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ntfs::{JournalInfo, tests::usn_v2};

    #[test]
    fn a_wrapped_journal_does_not_reach_back() {
        assert!(reaches_back(Some(99), 100));
        assert!(!reaches_back(Some(100), 100), "older records may be gone");
        assert!(!reaches_back(None, 100), "an empty journal proves nothing");
    }

    #[test]
    fn a_stored_folder_index_catches_up() {
        let dir = std::env::temp_dir().join(format!("findwren-catch-up-{}", std::process::id()));
        let data = dir.join("data");
        std::fs::create_dir_all(data.join("old")).unwrap();
        for f in ["stays.txt", "goes.txt", "old\\x.txt"] {
            std::fs::write(data.join(f), b"1").unwrap();
        }
        let built = FileIndex::new();
        built.set_use_mft(false);
        built.build(&[data.clone()], &[]).unwrap();
        built.save(&dir.join("i.db")).unwrap();

        // Changes while no program was running.
        std::fs::remove_file(data.join("goes.txt")).unwrap();
        std::fs::remove_dir_all(data.join("old")).unwrap();
        std::fs::create_dir(data.join("new")).unwrap();
        std::fs::write(data.join("new\\y.txt"), b"1").unwrap();
        std::fs::write(data.join("stays.txt"), b"longer").unwrap();

        let index = Arc::new(FileIndex::new());
        index.adopt(FileIndex::load(&dir.join("i.db")).unwrap(), vec![data.clone(), dir.join("offline")], vec![]);
        let target = Arc::clone(&index);
        let _live = LiveUpdates::start(&index, false, Arc::new(move |b| drop(target.apply_batch(&b))));
        let has = |p: &str| index.get(&data.join(p).to_string_lossy()).map(|e| e.size);
        let done = || (has("new\\y.txt"), has("stays.txt"), has("goes.txt"), has("old"), has("old\\x.txt")) == (Some(1), Some(6), None, None, None);
        let start = std::time::Instant::now();
        while !done() && start.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(done());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn journal_records_become_paths() {
        const CLOSE: u32 = 0x8000_0000;
        let mut tree = DirTree::new('F', JournalInfo { id: 1, next_usn: 0 });
        let mut buf = vec![0u8; 8];
        for r in [
            usn_v2(20, 5, ntfs::USN_REASON_FILE_CREATE, 0x10, "dir"),
            usn_v2(21, 20, ntfs::USN_REASON_FILE_CREATE, 0x20, "a.txt"),
            usn_v2(21, 20, ntfs::USN_REASON_FILE_CREATE | CLOSE, 0x20, "a.txt"),
            usn_v2(20, 5, ntfs::USN_REASON_RENAME_OLD_NAME, 0x10, "dir"),
            usn_v2(20, 5, ntfs::USN_REASON_RENAME_NEW_NAME, 0x10, "moved"),
            usn_v2(22, 20, 0x1, 0x20, "b.txt"),
            usn_v2(23, 5, ntfs::USN_REASON_FILE_DELETE | CLOSE, 0x20, "gone.txt"),
            usn_v2(24, 999, 0x1, 0x20, "orphan.txt"),
        ] {
            buf.extend(r);
        }
        let mut records = Vec::new();
        ntfs::parse_usn_buffer(&buf, |r| records.push(r));
        let b = records_to_batch(&mut tree, &records);
        assert_eq!(b.added, ["F:\\dir", "F:\\dir\\a.txt", "F:\\moved", "F:\\moved\\b.txt"]);
        assert_eq!(b.removed, ["F:\\dir", "F:\\gone.txt"]);
        assert_eq!(tree.path(20).as_deref(), Some("F:\\moved"));

        let del = ntfs::decode_usn_record_v2(&usn_v2(20, 5, ntfs::USN_REASON_FILE_DELETE, 0x10, "moved")).unwrap();
        assert_eq!(records_to_batch(&mut tree, &[del]).removed, ["F:\\moved"]);
        assert_eq!(tree.path(20), None);
    }
}
