//! Live index updates: the NTFS change journal for volumes we may open,
//! `ReadDirectoryChangesW` (via `notify`) for everything else.

use crate::index::{FILETIME_TO_UNIX_EPOCH, FileIndex};
use crate::ntfs::{self, DirTree, UsnRecord};
use anyhow::Result;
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
                    let (index, cb, stop) = (Arc::clone(index), Arc::clone(&callback), Arc::clone(&stop));
                    std::thread::spawn(move || follow_journal(tree, since, &index, &cb, &stop));
                }
                None => folders.push(root),
            }
        }
        let _folders = if folders.is_empty() { None } else { Some(FileWatcher::new(&folders, callback)?) };
        Ok(Self { stop, _folders, journaled })
    }
}

impl Drop for LiveUpdates {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn follow_journal(mut tree: DirTree, since: u64, index: &FileIndex, callback: &Callback, stop: &AtomicBool) {
    let letter = tree.letter;
    while !stop.load(Ordering::Relaxed) {
        let mut records = Vec::new();
        let read = ntfs::Volume::open(letter).and_then(|vol| {
            // Drain everything pending on one handle.
            loop {
                let from = tree.journal.next_usn;
                tree.journal.next_usn = vol.read_journal(tree.journal.id, from, |r| {
                    if r.timestamp >= since {
                        records.push(r);
                    }
                })?;
                if tree.journal.next_usn == from || records.len() > 50_000 {
                    return Ok(());
                }
            }
        });
        let batch = records_to_batch(&mut tree, &records);
        if !batch.added.is_empty() || !batch.removed.is_empty() {
            callback(batch);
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
            watcher.watch(path.as_ref(), RecursiveMode::Recursive)?;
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
