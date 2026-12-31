//! File index: storage, NTFS enumeration, USN journal, binary persistence.
//!
//! Design:
//!  * whole NTFS volumes are enumerated straight from the MFT (`ntfs.rs`)
//!  * everything else is walked with `FindFirstFileExW` + `FIND_FIRST_EX_LARGE_FETCH`
//!  * a compact on-disk database with a fixed header + packed records

use crate::ntfs::{self, DirTree};
use crate::query::wildcard_match;
use crate::watcher::ChangeBatch;
use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use windows::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FIND_FIRST_EX_LARGE_FETCH, FindClose, FindExInfoStandard,
    FindExSearchNameMatch, FindFirstFileExW, FindNextFileW, WIN32_FIND_DATAW,
};
use windows::core::PCWSTR;

// ------------------------------------------------------------------ constants

pub const FILE_ATTRIBUTE_READONLY: u32 = 0x0000_0001;
pub const FILE_ATTRIBUTE_HIDDEN: u32 = 0x0000_0002;
pub const FILE_ATTRIBUTE_SYSTEM: u32 = 0x0000_0004;
pub const FILE_ATTRIBUTE_DIRECTORY_ATTR: u32 = 0x0000_0010;
pub const FILE_ATTRIBUTE_ARCHIVE: u32 = 0x0000_0020;
pub const FILE_ATTRIBUTE_NORMAL_ATTR: u32 = 0x0000_0080;
pub const FILE_ATTRIBUTE_TEMPORARY: u32 = 0x0000_0100;
pub const FILE_ATTRIBUTE_SPARSE_FILE: u32 = 0x0000_0200;
pub const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
pub const FILE_ATTRIBUTE_COMPRESSED: u32 = 0x0000_0800;
pub const FILE_ATTRIBUTE_OFFLINE: u32 = 0x0000_1000;
pub const FILE_ATTRIBUTE_NOT_CONTENT_INDEXED: u32 = 0x0000_2000;
pub const FILE_ATTRIBUTE_ENCRYPTED: u32 = 0x0000_4000;

/// 100ns ticks between the Windows epoch (1601-01-01) and the Unix epoch.
pub const FILETIME_TO_UNIX_EPOCH: u64 = 116_444_736_000_000_000;

pub const DB_MAGIC: u32 = 0x4E52_5746; // "FWRN"
pub const DB_VERSION: u32 = 4;

// ------------------------------------------------------------------ types

/// One indexed file or folder. Name, extension and parent are parts of the
/// path, which the index's lookup table shares, so each path is stored once.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(from = "Fields", into = "Fields")]
pub struct FileEntry {
    pub path: Arc<str>,
    name_at: u32,
    pub size: u64,
    /// Unix seconds; 0 == unknown.
    pub created: u64,
    pub modified: u64,
    pub accessed: u64,
    pub attributes: u32,
    pub is_file: bool,
    pub depth: u32,
}

/// JSON form of an entry.
#[derive(Serialize, Deserialize)]
struct Fields {
    path: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    extension: String,
    size: u64,
    created: u64,
    modified: u64,
    accessed: u64,
    attributes: u32,
    is_file: bool,
    depth: u32,
    #[serde(default)]
    parent: String,
}

impl From<Fields> for FileEntry {
    fn from(f: Fields) -> Self {
        Self {
            size: f.size,
            created: f.created,
            modified: f.modified,
            accessed: f.accessed,
            attributes: f.attributes,
            ..Self::new(f.path, f.is_file, f.depth)
        }
    }
}

impl From<FileEntry> for Fields {
    fn from(e: FileEntry) -> Self {
        Self {
            path: e.path.to_string(),
            name: e.name().into(),
            extension: e.extension().to_lowercase(),
            size: e.size,
            created: e.created,
            modified: e.modified,
            accessed: e.accessed,
            attributes: e.attributes,
            is_file: e.is_file,
            depth: e.depth,
            parent: e.parent().into(),
        }
    }
}

impl FileEntry {
    pub fn new(path: impl Into<Arc<str>>, is_file: bool, depth: u32) -> Self {
        let path = path.into();
        let name_at = path.rfind(['\\', '/']).map_or(0, |i| i + 1) as u32;
        Self { path, name_at, size: 0, created: 0, modified: 0, accessed: 0, attributes: 0, is_file, depth }
    }

    pub fn name(&self) -> &str {
        &self.path[self.name_at as usize..]
    }

    /// As written in the name, without the dot.
    pub fn extension(&self) -> &str {
        match self.name().rfind('.') {
            Some(i) => &self.name()[i + 1..],
            None => "",
        }
    }

    pub fn parent(&self) -> &str {
        parent_of(&self.path)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IndexStats {
    pub total_files: u64,
    pub total_folders: u64,
    pub total_size: u64,
    pub indexed_at: u64,
    pub index_duration_ms: u64,
    /// How the index was built: `MFT`, `walker` or `MFT+walker`.
    pub method: String,
}

/// Sort keys of the result list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SortKey {
    Name,
    FullPath,
    Size,
    Extension,
    Created,
    Modified,
    Accessed,
    Attributes,
    Parent,
}

impl Default for SortKey {
    fn default() -> Self {
        Self::Name
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SortOrder {
    Ascending,
    Descending,
}

impl Default for SortOrder {
    fn default() -> Self {
        Self::Ascending
    }
}

// ------------------------------------------------------------------ index

/// The live index. Reads are lock-free-ish through `RwLock`; writes take the write lock.
pub struct FileIndex {
    inner: RwLock<IndexInner>,
    /// Monotonic counter bumped on every mutation, so the GUI can skip re-render.
    version: AtomicU64,
    /// Directory trees of the MFT-indexed volumes, for the journal watcher.
    volumes: Mutex<Vec<DirTree>>,
    /// Up to when (Unix seconds) each volume's journal has been applied.
    applied: Mutex<HashMap<char, u64>>,
    order: Mutex<Option<(u64, SortKey, Arc<Vec<u32>>)>>,
}

/// What a change did to the index.
#[derive(Debug, Default)]
pub struct Delta {
    pub removed: Vec<Arc<FileEntry>>,
    pub added: Vec<Arc<FileEntry>>,
    /// Everything was indexed again; the lists are empty.
    pub rebuilt: bool,
}

impl Delta {
    pub fn is_empty(&self) -> bool {
        self.removed.is_empty() && self.added.is_empty() && !self.rebuilt
    }
}

struct IndexInner {
    /// Shared, so result lists stay valid while the index changes.
    entries: Vec<Arc<FileEntry>>,
    /// path -> index position. Kept in sync with `entries`.
    by_path: HashMap<Arc<str>, usize>,
    stats: IndexStats,
    roots: Vec<PathBuf>,
    exclude: Vec<String>,
    use_mft: bool,
    /// Loaded from a file: changes since then are still to be found.
    stored: bool,
}

impl FileIndex {
    pub fn new() -> Self {
        Self {
            inner: RwLock::new(IndexInner {
                entries: Vec::new(),
                by_path: HashMap::new(),
                stats: IndexStats::default(),
                roots: Vec::new(),
                exclude: Vec::new(),
                use_mft: true,
                stored: false,
            }),
            version: AtomicU64::new(0),
            volumes: Mutex::new(Vec::new()),
            applied: Mutex::default(),
            order: Mutex::new(None),
        }
    }

    pub fn with_config(roots: Vec<PathBuf>, exclude: Vec<String>) -> Self {
        let idx = Self::new();
        {
            let mut inner = idx.inner.write().unwrap();
            inner.roots = roots;
            inner.exclude = exclude;
        }
        idx
    }

    // ---------------------------------------------------------- queries

    pub fn stats(&self) -> IndexStats {
        self.inner.read().unwrap().stats.clone()
    }

    pub fn entries(&self) -> Vec<Arc<FileEntry>> {
        self.inner.read().unwrap().entries.clone()
    }

    /// Read access without cloning every entry.
    pub fn with_entries<T>(&self, f: impl FnOnce(&[Arc<FileEntry>]) -> T) -> T {
        f(&self.inner.read().unwrap().entries)
    }

    pub fn len(&self) -> usize {
        self.inner.read().unwrap().entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Acquire)
    }

    pub fn roots(&self) -> Vec<PathBuf> {
        self.inner.read().unwrap().roots.clone()
    }

    /// Entry positions in ascending order of `key`, cached until the index
    /// changes. Call inside `with_entries`, which keeps it from changing.
    pub fn order(&self, key: SortKey, entries: &[Arc<FileEntry>]) -> Arc<Vec<u32>> {
        let version = self.version();
        let mut cached = self.order.lock().unwrap();
        if let Some((v, k, o)) = &*cached {
            if (*v, *k) == (version, key) {
                return Arc::clone(o);
            }
        }
        let mut o: Vec<u32> = (0..entries.len() as u32).collect();
        sort_positions(&mut o, entries, key);
        let o = Arc::new(o);
        *cached = Some((version, key, Arc::clone(&o)));
        o
    }

    /// Look up an entry by exact path.
    pub fn get(&self, path: &str) -> Option<Arc<FileEntry>> {
        let inner = self.inner.read().unwrap();
        inner.by_path.get(path).map(|&i| inner.entries[i].clone())
    }

    // ---------------------------------------------------------- mutation

    /// Insert or replace one entry. Returns true when the index changed.
    pub fn upsert(&self, entry: FileEntry) -> bool {
        !self.apply_changes(&[], vec![entry]).is_empty()
    }

    /// Remove a path. Returns true when something was removed.
    pub fn remove(&self, path: &str) -> bool {
        !self.apply_changes(&[path.to_string()], Vec::new()).is_empty()
    }

    /// Apply removals (folders take their contents with them), then additions.
    pub fn apply_changes(&self, removed: &[String], added: Vec<FileEntry>) -> Delta {
        let mut inner = self.inner.write().unwrap();
        let mut delta = Delta::default();
        delta.removed.extend(removed.iter().filter_map(|p| inner.take(p)));
        let folders: HashSet<Arc<str>> = delta.removed.iter().filter(|e| !e.is_file).map(|e| Arc::clone(&e.path)).collect();
        if !folders.is_empty() {
            let inside: Vec<Arc<str>> = inner
                .entries
                .iter()
                .filter(|e| ancestors(&e.path).any(|a| folders.contains(a)))
                .map(|e| e.path.clone())
                .collect();
            delta.removed.extend(inside.iter().filter_map(|p| inner.take(p)));
        }
        for e in added {
            if let Some((old, new)) = inner.put(e) {
                delta.removed.extend(old);
                delta.added.push(new);
            }
        }
        if !delta.is_empty() {
            self.version.fetch_add(1, Ordering::Release);
        }
        delta
    }

    /// Apply a watcher batch. The file system is the source of truth: records
    /// may be old, so a path reported as deleted can exist again and the other
    /// way round.
    pub fn apply_batch(&self, batch: &ChangeBatch) -> Delta {
        if batch.rescan {
            // Not the configured roots: an index loaded from disk has none.
            let roots = self.top_folders();
            let exclude = self.inner.read().unwrap().exclude.clone();
            let rebuilt = !roots.is_empty() && self.build(&roots, &exclude).is_ok();
            return Delta { rebuilt, ..Default::default() };
        }
        if !batch.refresh.is_empty() {
            return self.refresh(&batch.refresh);
        }
        let exclude = lower_excludes(&self.inner.read().unwrap().exclude);
        let (mut removed, mut added) = (Vec::new(), Vec::new());
        let mut done: HashSet<&str> = HashSet::new();
        for p in batch.removed.iter().chain(&batch.added).filter(|p| done.insert(p)) {
            if ancestors(p).any(|a| is_excluded(a, &exclude)) {
                continue;
            }
            match look_up(p) {
                Lookup::Found(raw) if raw.is_dir && is_excluded(p, &exclude) => {}
                Lookup::Found(raw) => {
                    // A folder that was moved in arrives without events for its contents.
                    let new_folder = raw.is_dir && !raw.is_junction() && self.get(p).is_none();
                    let e = raw.into_entry(depth_of(p));
                    if new_folder {
                        added.extend(scan_root(p, e.depth, &exclude));
                    }
                    added.push(e);
                }
                Lookup::Missing => removed.push(p.clone()),
                // The volume still tells what we may not see in the folder.
                Lookup::Denied => {
                    let Some(&(letter, frn, attributes)) = batch.seen.get(p) else {
                        if batch.removed.contains(p) {
                            removed.push(p.clone());
                        }
                        continue;
                    };
                    if attributes & ntfs::FILE_ATTRIBUTE_DIRECTORY != 0 && is_excluded(p, &exclude) {
                        continue;
                    }
                    match ntfs::Volume::open(letter).ok().map(|v| v.record(frn)) {
                        Some(Some(m)) => added.push(from_record(p.as_str(), attributes, &m, depth_of(p))),
                        Some(None) => removed.push(p.clone()),
                        None => {}
                    }
                }
            }
        }
        self.apply_changes(&removed, added)
    }

    /// Folders the index starts from: the configured roots, or for a loaded
    /// index every parent folder that is not an entry itself.
    pub fn top_folders(&self) -> Vec<PathBuf> {
        let inner = self.inner.read().unwrap();
        if !inner.roots.is_empty() {
            return inner.roots.clone();
        }
        let tops: HashSet<&str> = inner
            .entries
            .iter()
            .map(|e| e.parent())
            .filter(|p| !p.is_empty() && !inner.by_path.contains_key(*p))
            .chain(inner.entries.iter().filter(|e| e.parent().is_empty()).map(|e| &*e.path))
            .collect();
        tops.iter()
            .filter(|t| !ancestors(t).any(|a| tops.contains(a)))
            .map(|t| if t.ends_with(':') { PathBuf::from(format!("{t}\\")) } else { PathBuf::from(t) })
            .collect()
    }

    /// Was this index read from a file and not built since?
    pub fn is_stored(&self) -> bool {
        self.inner.read().unwrap().stored
    }

    /// Following these volumes starts now; the index is as old as it says.
    pub fn reset_applied(&self, letters: &[char]) {
        let at = self.stats().indexed_at;
        *self.applied.lock().unwrap() = letters.iter().map(|l| (*l, at)).collect();
    }

    /// Every change on the volume up to `time` (Unix seconds) is in the index.
    pub fn note_applied(&self, letter: char, time: u64) {
        self.applied.lock().unwrap().insert(letter, time);
    }

    /// Compare folders with the disk again, without touching anything else.
    fn refresh(&self, folders: &[PathBuf]) -> Delta {
        let exclude = lower_excludes(&self.inner.read().unwrap().exclude);
        let mut delta = Delta::default();
        for root in folders.iter().map(|f| normalize_root(f)) {
            // A drive that is not connected keeps its entries.
            if !Path::new(&format!("{root}\\")).is_dir() {
                continue;
            }
            let found = scan_root(&root, depth_of(&root), &exclude);
            let there: HashSet<&str> = found.iter().map(|e| &*e.path).collect();
            let below = format!("{root}\\");
            let gone: Vec<String> = self.with_entries(|entries| {
                let gone = entries.iter().filter(|e| e.path.starts_with(&below) && !there.contains(&*e.path));
                gone.map(|e| e.path.to_string()).collect()
            });
            let d = self.apply_changes(&gone, found);
            delta.removed.extend(d.removed);
            delta.added.extend(d.added);
        }
        delta
    }

    /// Hand the directory trees to the journal watcher.
    pub fn take_volumes(&self) -> Vec<DirTree> {
        std::mem::take(&mut self.volumes.lock().unwrap())
    }

    /// Allow or forbid direct MFT access for the next build.
    pub fn set_use_mft(&self, on: bool) {
        self.inner.write().unwrap().use_mft = on;
    }

    pub fn clear(&self) {
        let mut inner = self.inner.write().unwrap();
        inner.entries.clear();
        inner.by_path.clear();
        recompute_stats(&mut inner);
        self.version.fetch_add(1, Ordering::Release);
    }

    // ---------------------------------------------------------- build

    /// Full enumeration of every root, one thread per root. NTFS volume roots
    /// come straight from the MFT when we may open the volume; anything else,
    /// or a volume that refuses, is walked.
    pub fn build(&self, roots: &[PathBuf], exclude: &[String]) -> Result<()> {
        let start = Instant::now();
        let use_mft = self.inner.read().unwrap().use_mft;
        let exclude_lower = lower_excludes(exclude);

        let mut volumes: Vec<FileEntry> = Vec::new();
        let handles: Vec<_> = roots
            .iter()
            .map(|r| normalize_root(r))
            .map(|root| {
                if ntfs::volume_letter(&root).is_some() {
                    volumes.push(FileEntry::new(root.as_str(), false, 0));
                }
                let ex = exclude_lower.clone();
                std::thread::spawn(move || {
                    if let Some(letter) = ntfs::volume_letter(&root).filter(|&l| use_mft && ntfs::is_ntfs(l)) {
                        match scan_mft(letter, &ex) {
                            Ok((entries, tree)) => return (entries, Some(tree)),
                            Err(e) => eprintln!("MFT unavailable, walking folders instead: {e:#}"),
                        }
                    }
                    (scan_root(&root, depth_of(&root), &ex), None)
                })
            })
            .collect();

        let mut all = volumes;
        let mut trees = Vec::new();
        let mut walked = false;
        for h in handles {
            let (entries, tree) = h.join().map_err(|_| anyhow!("index thread panicked"))?;
            all.extend(entries);
            walked |= tree.is_none();
            trees.extend(tree);
        }

        // Sort by path so the by_path map and prefix search are stable;
        // overlapping roots would otherwise index a file twice.
        all.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        all.dedup_by(|a, b| a.path == b.path);

        {
            let mut inner = self.inner.write().unwrap();
            inner.roots = roots.to_vec();
            inner.exclude = exclude.to_vec();
            inner.stored = false;
            inner.by_path = HashMap::with_capacity(all.len());
            for (i, e) in all.iter().enumerate() {
                inner.by_path.insert(Arc::clone(&e.path), i);
            }
            inner.entries = all.into_iter().map(Arc::new).collect();
            recompute_stats(&mut inner);
            inner.stats.method = match (trees.is_empty(), walked) {
                (false, false) => "MFT",
                (false, true) => "MFT+walker",
                _ => "walker",
            }
            .into();
            inner.stats.indexed_at = now_unix();
            inner.stats.index_duration_ms = start.elapsed().as_millis() as u64;
            self.version.fetch_add(1, Ordering::Release);
        }
        *self.volumes.lock().unwrap() = trees;
        Ok(())
    }

    // ---------------------------------------------------------- persistence

    /// Write the database: header, then per entry the length of the path prefix
    /// shared with the entry before, the rest of the path, and the metadata, all
    /// numbers as LEB128. Entries are sorted by path, so little is repeated.
    pub fn save(&self, path: &Path) -> Result<()> {
        let file = File::create(path).context("Failed to create index file")?;
        self.write(std::io::BufWriter::with_capacity(1 << 20, file))
    }

    fn write(&self, mut w: impl Write) -> Result<()> {
        // Live updates carried the index further than the time it was built.
        // Read this first: the entries may be newer than it says, never older.
        let applied = self.applied.lock().unwrap().values().min().copied().unwrap_or(0);
        // A busy disk must not hold up searches: copy the entries (pointers
        // only) and let go of the index before anything is written.
        let (entries, stats) = {
            let inner = self.inner.read().unwrap();
            (inner.entries.clone(), inner.stats.clone())
        };
        w.write_all(&DB_MAGIC.to_le_bytes())?;
        w.write_all(&DB_VERSION.to_le_bytes())?;
        w.write_all(&(entries.len() as u64).to_le_bytes())?;
        w.write_all(&stats.indexed_at.max(applied).to_le_bytes())?;
        w.write_all(&stats.index_duration_ms.to_le_bytes())?;

        let mut sorted: Vec<&FileEntry> = entries.iter().map(|e| &**e).collect();
        sorted.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        let mut last = "";
        let mut b = Vec::with_capacity(512);
        for e in sorted {
            let shared = last.bytes().zip(e.path.bytes()).take_while(|(a, b)| a == b).count();
            b.clear();
            put_number(&mut b, shared as u64);
            put_number(&mut b, (e.path.len() - shared) as u64);
            b.extend_from_slice(&e.path.as_bytes()[shared..]);
            // Times are mostly close together: store differences.
            let zigzag = |a: u64, b: u64| {
                let d = a.wrapping_sub(b) as i64;
                ((d << 1) ^ (d >> 63)) as u64
            };
            put_number(&mut b, e.size << 1 | e.is_file as u64);
            put_number(&mut b, e.modified);
            put_number(&mut b, zigzag(e.created, e.modified));
            put_number(&mut b, zigzag(e.accessed, e.modified));
            put_number(&mut b, e.attributes as u64);
            put_number(&mut b, e.depth as u64);
            w.write_all(&b)?;
            last = &e.path;
        }
        w.flush()?;
        Ok(())
    }

    /// Read the database.
    pub fn load(path: &Path) -> Result<Self> {
        let data = std::fs::read(path).context("Failed to open index file")?;
        if data.len() < 32 || data[0..4] != DB_MAGIC.to_le_bytes() {
            return Err(anyhow!("{} is not a Findwren index", path.display()));
        }
        let version = u32::from_le_bytes(data[4..8].try_into()?);
        if version != DB_VERSION {
            return Err(anyhow!("index version {version} is not supported, expected {DB_VERSION}"));
        }
        let word = |i: usize| u64::from_le_bytes(data[i..i + 8].try_into().unwrap());
        let (count, indexed_at, duration) = (word(8) as usize, word(16), word(24));
        let mut rest = &data[32..];
        let damaged = || anyhow!("{} is damaged", path.display());
        if count > rest.len() {
            return Err(damaged());
        }

        let mut inner = IndexInner {
            entries: Vec::with_capacity(count),
            by_path: HashMap::with_capacity(count),
            stats: IndexStats { indexed_at, index_duration_ms: duration, ..Default::default() },
            roots: Vec::new(),
            exclude: Vec::new(),
            use_mft: true,
            stored: true,
        };
        let mut current: Vec<u8> = Vec::new();
        for i in 0..count {
            let mut next = || take_number(&mut rest).ok_or_else(damaged);
            let (shared, len) = (next()? as usize, next()? as usize);
            if shared > current.len() || len > rest.len() {
                return Err(damaged());
            }
            current.truncate(shared);
            current.extend_from_slice(&rest[..len]);
            rest = &rest[len..];
            let mut next = || take_number(&mut rest).ok_or_else(damaged);
            let size = next()?;
            let modified = next()?;
            let mut near = || next().map(|z| modified.wrapping_add((z >> 1) ^ (z & 1).wrapping_neg()));
            let (created, accessed) = (near()?, near()?);
            let (attributes, depth) = (next()? as u32, next()? as u32);
            let path = std::str::from_utf8(&current).map_err(|_| damaged())?;
            let e = FileEntry {
                size: size >> 1,
                created,
                modified,
                accessed,
                attributes,
                ..FileEntry::new(path, size & 1 == 1, depth)
            };
            inner.by_path.insert(Arc::clone(&e.path), i);
            inner.entries.push(Arc::new(e));
        }
        recompute_stats(&mut inner);
        Ok(Self {
            inner: RwLock::new(inner),
            version: AtomicU64::new(1),
            volumes: Mutex::new(Vec::new()),
            applied: Mutex::default(),
            order: Mutex::new(None),
        })
    }

    /// Take over the contents of an index loaded from disk.
    pub fn adopt(&self, other: FileIndex, roots: Vec<PathBuf>, exclude: Vec<String>) {
        let mut loaded = other.inner.into_inner().unwrap();
        let mut inner = self.inner.write().unwrap();
        (loaded.roots, loaded.exclude, loaded.use_mft) = (roots, exclude, inner.use_mft);
        *inner = loaded;
        self.version.fetch_add(1, Ordering::Release);
    }

}

// ------------------------------------------------------------------ helpers

pub(crate) fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{} {}", bytes, UNITS[0])
    } else {
        format!("{:.2} {}", v, UNITS[i])
    }
}

pub fn parent_of(path: &str) -> &str {
    match path.rfind(['\\', '/']) {
        Some(i) => &path[..i],
        None => "",
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn filetime_to_unix(ft: windows::Win32::Foundation::FILETIME) -> u64 {
    ticks_to_unix(((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64)
}

fn ticks_to_unix(ticks: u64) -> u64 {
    ticks.saturating_sub(FILETIME_TO_UNIX_EPOCH) / 10_000_000
}

/// Backslashes only, no trailing separator: `f:/x/` -> `f:\x`, `C:\` -> `C:`.
fn normalize_root(root: &Path) -> String {
    let s = root.to_string_lossy().replace('/', "\\");
    match ntfs::volume_letter(&s) {
        Some(l) => format!("{l}:"),
        None => s.trim_end_matches('\\').to_string(),
    }
}

/// Lift the 260-character limit for absolute drive paths.
fn verbatim(path: &str) -> String {
    match path.as_bytes() {
        [d, b':', b'\\', ..] if d.is_ascii_alphabetic() => format!("\\\\?\\{path}"),
        _ => path.to_string(),
    }
}

/// Folders below a volume root count from 1, as in a volume scan.
fn depth_of(path: &str) -> u32 {
    path.matches('\\').count() as u32
}

/// Every parent folder of a path, nearest first.
fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    path.rmatch_indices('\\').map(|(i, _)| &path[..i])
}

fn lower_excludes(exclude: &[String]) -> Vec<String> {
    let clean = |e: &String| e.replace('/', "\\").trim_end_matches('\\').to_lowercase();
    exclude.iter().map(clean).filter(|e| !e.is_empty()).collect()
}

/// Is this very folder left out? As in Everything, an exclusion with a `\` is
/// a full path, any other a folder name anywhere; both may hold wildcards.
fn is_excluded(dir: &str, exclude_lower: &[String]) -> bool {
    !exclude_lower.is_empty() && {
        let lower = dir.to_lowercase();
        let name = lower.rsplit('\\').next().unwrap_or(&lower);
        exclude_lower.iter().any(|ex| {
            let what = if ex.contains('\\') { &lower } else { name };
            if ex.contains(['*', '?']) { wildcard_match(what, ex) } else { what == ex }
        })
    }
}

/// Is this folder or one above it left out?
fn in_excluded(dir: &str, exclude_lower: &[String]) -> bool {
    !exclude_lower.is_empty() && (is_excluded(dir, exclude_lower) || ancestors(dir).any(|a| is_excluded(a, exclude_lower)))
}

/// Enumerate one directory with the large-fetch flag NTFS search tools use.
fn enumerate_dir(dir: &str) -> Result<Vec<RawEntry>> {
    let mut out = Vec::new();
    find_each(&verbatim(&format!("{dir}\\*")), |fd| {
        let name = wide_to_string(&fd.cFileName);
        if !name.is_empty() && name != "." && name != ".." {
            out.push(RawEntry::new(format!("{dir}\\{name}"), fd));
        }
    })?;
    Ok(out)
}

enum Lookup {
    Found(RawEntry),
    Missing,
    /// It may exist, but this process cannot look into the folder.
    Denied,
}

/// Current metadata of one path.
fn look_up(path: &str) -> Lookup {
    const E_ACCESSDENIED: i32 = 0x8007_0005u32 as i32;
    let mut out = Lookup::Missing;
    let name = parent_of(path).len() + 1;
    let found = find_each(&verbatim(path), |fd| {
        // Windows also finds other capitals and short names: not this entry.
        if path.get(name..).is_none_or(|n| n == wide_to_string(&fd.cFileName)) {
            out = Lookup::Found(RawEntry::new(path.to_string(), fd));
        }
    });
    match found {
        Err(e) if e.downcast_ref::<windows::core::Error>().is_some_and(|e| e.code().0 == E_ACCESSDENIED) => Lookup::Denied,
        _ => out,
    }
}

/// An entry from an MFT file record.
fn from_record(path: impl Into<Arc<str>>, attributes: u32, m: &ntfs::Meta, depth: u32) -> FileEntry {
    let is_dir = attributes & ntfs::FILE_ATTRIBUTE_DIRECTORY != 0;
    FileEntry {
        size: if is_dir { 0 } else { m.size },
        created: ticks_to_unix(m.created),
        modified: ticks_to_unix(m.modified),
        accessed: ticks_to_unix(m.accessed),
        attributes,
        ..FileEntry::new(path, !is_dir, depth)
    }
}

fn find_each(pattern: &str, mut sink: impl FnMut(&WIN32_FIND_DATAW)) -> Result<()> {
    let pattern = wide(pattern);
    unsafe {
        let mut fd = WIN32_FIND_DATAW::default();
        let h = FindFirstFileExW(
            PCWSTR(pattern.as_ptr()),
            FindExInfoStandard,
            &mut fd as *mut WIN32_FIND_DATAW as *mut core::ffi::c_void,
            FindExSearchNameMatch,
            None,
            FIND_FIRST_EX_LARGE_FETCH,
        )?;
        if h == INVALID_HANDLE_VALUE {
            return Err(anyhow!("search handle is invalid"));
        }
        loop {
            sink(&fd);
            if FindNextFileW(h, &mut fd).is_err() {
                break;
            }
        }
        let _ = FindClose(h);
    }
    Ok(())
}

struct RawEntry {
    path: String,
    size: u64,
    created: u64,
    modified: u64,
    accessed: u64,
    attributes: u32,
    reparse_tag: u32,
    is_dir: bool,
}

impl RawEntry {
    fn new(path: String, fd: &WIN32_FIND_DATAW) -> Self {
        let is_dir = fd.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
        Self {
            path,
            size: if is_dir { 0 } else { ((fd.nFileSizeHigh as u64) << 32) | fd.nFileSizeLow as u64 },
            created: filetime_to_unix(fd.ftCreationTime),
            modified: filetime_to_unix(fd.ftLastWriteTime),
            accessed: filetime_to_unix(fd.ftLastAccessTime),
            attributes: fd.dwFileAttributes,
            reparse_tag: fd.dwReserved0,
            is_dir,
        }
    }

    fn is_junction(&self) -> bool {
        ntfs::is_junction(self.attributes, self.reparse_tag)
    }

    fn into_entry(self, depth: u32) -> FileEntry {
        FileEntry {
            size: self.size,
            created: self.created,
            modified: self.modified,
            accessed: self.accessed,
            attributes: self.attributes,
            ..FileEntry::new(self.path, !self.is_dir, depth)
        }
    }
}

fn wide_to_string(w: &[u16]) -> String {
    let len = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..len])
}

/// Depth-first scan below `root`, without excluded folders.
fn scan_root(root: &str, depth: u32, exclude: &[String]) -> Vec<FileEntry> {
    let mut out = Vec::new();
    if in_excluded(root, exclude) {
        return out;
    }
    let mut stack: Vec<(String, u32)> = vec![(root.to_string(), depth)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = enumerate_dir(&dir) else { continue };
        for e in entries {
            if e.is_dir && is_excluded(&e.path, exclude) {
                continue;
            }
            // Junctions are listed, but what is behind them belongs elsewhere.
            if e.is_dir && !e.is_junction() {
                stack.push((e.path.clone(), depth + 1));
            }
            out.push(e.into_entry(depth + 1));
        }
    }
    out
}

/// Index a whole NTFS volume from its MFT.
fn scan_mft(letter: char, exclude: &[String]) -> Result<(Vec<FileEntry>, DirTree)> {
    let vol = ntfs::Volume::open(letter)?;
    // Journal position first: changes made during the scan are replayed later.
    let mut tree = DirTree::new(letter, vol.journal()?);

    let (records, mft) = vol.scan(true)?;
    for r in records.iter().filter(|r| r.attributes & ntfs::FILE_ATTRIBUTE_DIRECTORY != 0) {
        tree.insert(r);
    }
    // Resolving paths dominates here; each thread keeps its own folder cache.
    let entries = std::thread::scope(|s| {
        let workers: Vec<_> = records
            .chunks(records.len() / 8 + 1)
            .map(|part| s.spawn({
                let (mft, tree) = (&mft, &tree);
                move || assemble(part, mft, tree, exclude)
            }))
            .collect();
        workers.into_iter().flat_map(|w| w.join().expect("assemble thread")).collect()
    });
    Ok((entries, tree))
}

/// Join names, tree and metadata into index entries.
fn assemble(
    records: &[ntfs::UsnRecord],
    mft: &ntfs::MftData,
    tree: &DirTree,
    exclude: &[String],
) -> Vec<FileEntry> {
    // Other names of hard-linked files; enumeration reports one name per file.
    let mut links: HashMap<u64, Vec<(u64, &str)>> = HashMap::new();
    for (record, parent, name) in &mft.links {
        links.entry(*record).or_default().push((*parent, name));
    }

    // parent record -> its path; None when outside the tree or excluded
    let mut parents: HashMap<u64, Option<(String, u32)>> = HashMap::new();
    let mut out = Vec::with_capacity(records.len() + mft.links.len());
    for r in records {
        if ntfs::is_metafile(r.frn) {
            continue;
        }
        let known = mft.get(r.frn);
        let (record, parent) = (r.frn & ntfs::FRN_MASK, r.parent_frn & ntfs::FRN_MASK);
        let others = links.get(&record).into_iter().flatten().copied();
        let others = others.filter(|&(p, n)| (p, n) != (parent, r.name.as_str()));
        for (parent, name) in std::iter::once((parent, r.name.as_str())).chain(others) {
            let Some((dir, depth)) = parents.entry(parent).or_insert_with(|| {
                let path = tree.path(parent)?;
                let hidden = in_excluded(&path, exclude);
                let depth = depth_of(&path);
                (!hidden).then_some((path, depth))
            }) else {
                continue;
            };
            let path = format!("{dir}\\{name}");
            if r.attributes & ntfs::FILE_ATTRIBUTE_DIRECTORY != 0 && is_excluded(&path, exclude) {
                continue;
            }
            let mut e = match known {
                Some(m) => from_record(path, r.attributes, m, 0),
                // Created or replaced between the two passes.
                None => match look_up(&path) {
                    Lookup::Found(raw) => raw.into_entry(0),
                    _ => continue,
                },
            };
            e.attributes = r.attributes;
            e.depth = *depth + 1;
            out.push(e);
        }
    }
    out
}

// ------------------------------------------------------------------ index internals

impl IndexInner {
    /// Insert or replace: the old entry, if any, and the new one. None when
    /// nothing changed.
    fn put(&mut self, e: FileEntry) -> Option<(Option<Arc<FileEntry>>, Arc<FileEntry>)> {
        let e = Arc::new(e);
        let old = match self.by_path.get(&e.path) {
            Some(&i) if self.entries[i] == e => return None,
            Some(&i) => {
                let old = std::mem::replace(&mut self.entries[i], e.clone());
                self.count(&old, -1);
                Some(old)
            }
            None => {
                self.by_path.insert(e.path.clone(), self.entries.len());
                self.entries.push(e.clone());
                None
            }
        };
        self.count(&e, 1);
        Some((old, e))
    }

    /// Remove one path in constant time (the last entry fills the hole).
    fn take(&mut self, path: &str) -> Option<Arc<FileEntry>> {
        let i = self.by_path.remove(path)?;
        let e = self.entries.swap_remove(i);
        if let Some(moved) = self.entries.get(i) {
            *self.by_path.get_mut(&moved.path).expect("indexed path") = i;
        }
        self.count(&e, -1);
        Some(e)
    }

    fn count(&mut self, e: &FileEntry, delta: i32) {
        let d = delta as i64;
        let s = &mut self.stats;
        if e.is_file {
            s.total_files = s.total_files.wrapping_add_signed(d);
            s.total_size = s.total_size.wrapping_add_signed(d * e.size as i64);
        } else {
            s.total_folders = s.total_folders.wrapping_add_signed(d);
        }
    }
}

fn recompute_stats(inner: &mut IndexInner) {
    let mut files = 0u64;
    let mut folders = 0u64;
    let mut size = 0u64;
    for e in &inner.entries {
        if e.is_file {
            files += 1;
            size += e.size;
        } else {
            folders += 1;
        }
    }
    inner.stats.total_files = files;
    inner.stats.total_folders = folders;
    inner.stats.total_size = size;
}

/// Sort key of one entry. Folders have no size and come before the smallest
/// file.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum KeyValue {
    Number(u64),
    Text(String),
}

pub fn key_value(e: &FileEntry, key: SortKey) -> KeyValue {
    match key {
        SortKey::Name => KeyValue::Text(e.name().to_lowercase()),
        SortKey::FullPath => KeyValue::Text(e.path.to_lowercase()),
        SortKey::Parent => KeyValue::Text(e.parent().to_lowercase()),
        SortKey::Extension => KeyValue::Text(e.extension().to_lowercase()),
        SortKey::Size => KeyValue::Number(if e.is_file { e.size + 1 } else { 0 }),
        SortKey::Created => KeyValue::Number(e.created),
        SortKey::Modified => KeyValue::Number(e.modified),
        SortKey::Accessed => KeyValue::Number(e.accessed),
        SortKey::Attributes => KeyValue::Number(e.attributes as u64),
    }
}

/// Sort positions by one key; ties keep their order.
pub fn sort_positions(p: &mut [u32], entries: &[Arc<FileEntry>], key: SortKey) {
    let sorted = |part: &[u32]| {
        let mut v: Vec<(KeyValue, u32)> = part.iter().map(|&i| (key_value(&entries[i as usize], key), i)).collect();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    };
    let mut all = if p.len() < 20_000 {
        sorted(p)
    } else {
        // Sort parts in parallel; the final sort only merges the runs.
        std::thread::scope(|s| {
            let sorted = &sorted;
            let parts: Vec<_> = p.chunks(p.len().div_ceil(8)).map(|c| s.spawn(move || sorted(c))).collect();
            parts.into_iter().flat_map(|t| t.join().expect("sort thread")).collect::<Vec<_>>()
        })
    };
    all.sort_by(|a, b| a.0.cmp(&b.0));
    p.iter_mut().zip(all).for_each(|(p, (_, i))| *p = i);
}

// ------------------------------------------------------------------ binary io

fn put_number(out: &mut Vec<u8>, mut n: u64) {
    while n >= 0x80 {
        out.push(n as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

fn take_number(b: &mut &[u8]) -> Option<u64> {
    let mut n = 0u64;
    for shift in (0..64).step_by(7) {
        let (&first, rest) = b.split_first()?;
        *b = rest;
        n |= ((first & 0x7F) as u64) << shift;
        if first & 0x80 == 0 {
            return Some(n);
        }
    }
    None
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str, is_file: bool, size: u64) -> FileEntry {
        let mut e = FileEntry::new(path.to_string(), is_file, path.split('\\').count() as u32);
        e.size = size;
        e
    }

    #[test]
    fn entry_parts() {
        let part = |p: &str| {
            let e = FileEntry::new(p, true, 1);
            (e.name().to_string(), e.extension().to_string())
        };
        assert_eq!(part("C:\\a\\b.TXT"), ("b.TXT".into(), "TXT".into()));
        assert_eq!(part("C:\\a.b\\noext"), ("noext".into(), "".into()));
        assert_eq!(part("C:\\a\\.hidden"), (".hidden".into(), "hidden".into()));
        let json = serde_json::to_value(FileEntry::new("C:\\a\\b.TXT", true, 1)).unwrap();
        assert_eq!((&json["name"], &json["extension"], &json["parent"]), (&"b.TXT".into(), &"txt".into(), &"C:\\a".into()));
        let back: FileEntry = serde_json::from_value(json).unwrap();
        assert_eq!(back, FileEntry::new("C:\\a\\b.TXT", true, 1));
    }

    #[test]
    fn parent_of_strips_last_component() {
        assert_eq!(parent_of("C:\\a\\b\\c.txt"), "C:\\a\\b");
        assert_eq!(parent_of("C:\\a"), "C:");
    }

    #[test]
    fn format_size_units() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(1023), "1023 B");
        assert_eq!(format_size(1024), "1.00 KB");
        assert_eq!(format_size(1024 * 1024), "1.00 MB");
        assert_eq!(format_size(1024u64.pow(3)), "1.00 GB");
    }

    #[test]
    fn upsert_and_remove_track_counts() {
        let idx = FileIndex::new();
        let a = entry("C:\\a.txt", true, 10);
        assert!(idx.upsert(a.clone()));
        assert_eq!(idx.len(), 1);
        assert!(idx.get("C:\\a.txt").is_some());
        // Same entry again is a no-op.
        assert!(!idx.upsert(a));
        assert!(idx.remove("C:\\a.txt"));
        assert_eq!(idx.len(), 0);
        assert!(!idx.remove("C:\\a.txt"));
    }

    #[test]
    fn binary_db_roundtrip() {
        let path = std::env::temp_dir().join(format!("findwren-db-{}.db", std::process::id()));
        let idx = FileIndex::new();
        let mut a = entry("C:\\x\\été.TXT", true, u64::MAX >> 1);
        (a.created, a.modified, a.accessed, a.attributes) = (5, 1_767_225_600, 1_767_225_601, 0x8000_0020);
        let mut b = entry("C:\\x\\étb", false, 0);
        b.created = u64::MAX;
        for e in [a.clone(), entry("C:\\x", false, 0), b.clone()] {
            idx.upsert(e);
        }
        idx.save(&path).unwrap();
        let loaded = FileIndex::load(&path).unwrap();
        assert_eq!(loaded.len(), 3);
        assert_eq!(*loaded.get(&a.path).unwrap(), a);
        assert_eq!(*loaded.get(&b.path).unwrap(), b, "paths may share half a character");
        assert_eq!((loaded.stats().total_files, loaded.stats().total_folders), (1, 2));

        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes[0..8], *b"FWRN\x04\0\0\0");
        assert_eq!(bytes[8..16], 3u64.to_le_bytes());
        assert_eq!(bytes[32..38], *b"\0\x04C:\\x", "first entry: nothing shared, four bytes");
        std::fs::write(&path, &bytes[..bytes.len() - 3]).unwrap();
        assert!(FileIndex::load(&path).is_err(), "cut short");
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn storing_does_not_hold_up_searches_or_changes() {
        /// A disk so slow that a change and a search come before each write ends.
        struct SlowDisk(Arc<FileIndex>, u64);
        impl Write for SlowDisk {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.1 += 1;
                let (index, n) = (Arc::clone(&self.0), self.1);
                let (tx, rx) = std::sync::mpsc::channel();
                std::thread::spawn(move || {
                    index.upsert(entry(&format!("C:\\new {n}.txt"), true, n));
                    let _ = tx.send(index.len());
                });
                rx.recv_timeout(std::time::Duration::from_secs(5)).expect("the index is locked while it is written");
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let idx = Arc::new(FileIndex::new());
        idx.upsert(entry("C:\\a.txt", true, 1));
        idx.write(SlowDisk(Arc::clone(&idx), 0)).unwrap();
        assert!(idx.len() > 2);
    }

    #[test]
    fn stored_index_notes_how_far_the_journal_was_applied() {
        let path = std::env::temp_dir().join(format!("findwren-applied-{}.db", std::process::id()));
        let idx = FileIndex::new();
        let saved = || {
            idx.save(&path).unwrap();
            FileIndex::load(&path).unwrap().stats().indexed_at
        };
        assert!(!idx.is_stored());
        assert_eq!(saved(), 0);
        idx.reset_applied(&['C', 'F']);
        idx.note_applied('C', 900);
        assert_eq!(saved(), 0, "F: is not that far yet");
        idx.note_applied('F', 700);
        assert_eq!(saved(), 700, "the volume furthest behind counts");
        assert!(FileIndex::load(&path).unwrap().is_stored());
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn load_rejects_foreign_file() {
        let dir = std::env::temp_dir();
        let path = dir.join("findwren_bad.db");
        std::fs::write(&path, b"not an index").unwrap();
        assert!(FileIndex::load(&path).is_err());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn sort_orders_by_key() {
        let v = [entry("C:\\b.txt", true, 5), entry("C:\\a.txt", true, 9), entry("C:\\dir", false, 0), entry("C:\\0", true, 0)].map(Arc::new);
        let order = |k| {
            let mut p = vec![0, 1, 2, 3];
            sort_positions(&mut p, &v, k);
            p
        };
        assert_eq!(order(SortKey::Name), [3, 1, 0, 2]);
        assert_eq!(order(SortKey::Size), [2, 3, 0, 1], "folders before empty files");
    }

    #[test]
    fn filetime_conversion_matches_known_value() {
        // 2026-01-01T00:00:00Z = 1767225600 unix = 134116992000000000 FILETIME
        let unix = 1_767_225_600u64;
        let ft_value = unix * 10_000_000 + FILETIME_TO_UNIX_EPOCH;
        assert_eq!(ft_value, 134_116_992_000_000_000);
        let ft = windows::Win32::Foundation::FILETIME {
            dwLowDateTime: ft_value as u32,
            dwHighDateTime: (ft_value >> 32) as u32,
        };
        assert_eq!(filetime_to_unix(ft), unix);
    }

    #[test]
    fn removing_a_folder_removes_its_contents_only() {
        let idx = FileIndex::new();
        for (p, f, n) in [("F:\\d", false, 0), ("F:\\d\\a.txt", true, 3), ("F:\\d\\s\\b.txt", true, 4), ("F:\\d2\\c.txt", true, 5)] {
            idx.upsert(entry(p, f, n));
        }
        assert_eq!((idx.stats().total_files, idx.stats().total_folders, idx.stats().total_size), (3, 1, 12));
        assert_eq!(idx.apply_changes(&["F:\\d".into()], vec![]).removed.len(), 3);
        assert_eq!(idx.len(), 1);
        assert_eq!((idx.stats().total_files, idx.stats().total_folders, idx.stats().total_size), (1, 0, 5));
        assert_eq!(idx.get("F:\\d2\\c.txt").unwrap().size, 5);
    }

    fn usn(frn: u64, parent: u64, attributes: u32, name: &str) -> ntfs::UsnRecord {
        ntfs::decode_usn_record_v2(&ntfs::tests::usn_v2(frn, parent, 0, attributes, name)).unwrap()
    }

    #[test]
    fn assemble_joins_names_tree_metadata_and_links() {
        const SEQ: u64 = 1 << 48;
        let records = [
            usn(SEQ | 5, SEQ | 5, 0x10, "."),
            usn(SEQ | 20, SEQ | 5, 0x10, "docs"),
            usn(SEQ | 21, SEQ | 20, 0x20, "a.TXT"),
            usn(SEQ | 22, SEQ | 5, 0x410, "junction"),
            usn(SEQ | 23, SEQ | 5, 0x410, "OneDrive"),
            usn(SEQ | 24, SEQ | 5, 0x10, "skip"),
            usn(SEQ | 25, SEQ | 24, 0x20, "hidden.txt"),
            usn(SEQ | 26, SEQ | 99, 0x20, "orphan.txt"),
            usn(SEQ, SEQ | 5, 0x06, "$MFT"),
        ];
        let mut tree = DirTree::new('F', ntfs::JournalInfo { id: 1, next_usn: 0 });
        let mut mft = ntfs::MftData::default();
        mft.meta.resize(30, ntfs::Meta { in_use: true, sequence: 1, ..Default::default() });
        mft.meta[21].size = 42;
        mft.meta[21].modified = FILETIME_TO_UNIX_EPOCH + 7 * 10_000_000;
        mft.meta[22].reparse_tag = 0xA000_0003;
        mft.meta[23].reparse_tag = 0x9000_001A;
        mft.links = vec![(21, 20, "a.TXT".into()), (21, 5, "link.txt".into())];
        for r in records.iter().filter(|r| r.attributes & 0x10 != 0) {
            tree.insert(r);
        }

        let mut got = assemble(&records, &mft, &tree, &["f:\\skip".to_string()]);
        got.sort_by(|a, b| a.path.cmp(&b.path));
        let paths: Vec<_> = got.iter().map(|e| (&*e.path, e.is_file, e.depth)).collect();
        assert_eq!(
            paths,
            [
                ("F:\\OneDrive", false, 1),
                ("F:\\docs", false, 1),
                ("F:\\docs\\a.TXT", true, 2),
                ("F:\\junction", false, 1),
                ("F:\\link.txt", true, 1),
            ]
        );
        let f = &got[2];
        assert_eq!((f.size, f.modified, f.attributes), (42, 7, 0x20));
        assert_eq!((f.extension(), f.parent()), ("TXT", "F:\\docs"));
    }

    #[test]
    fn top_folders_of_a_loaded_index() {
        let idx = FileIndex::new();
        for p in ["F:\\x\\y\\a", "F:\\x\\y\\a\\b.txt", "G:\\c.txt"] {
            idx.upsert(entry(p, p.ends_with("txt"), 0));
        }
        let mut tops = idx.top_folders();
        tops.sort();
        assert_eq!(tops, [PathBuf::from("F:\\x\\y"), PathBuf::from("G:\\")]);
    }

    #[test]
    fn roots_and_ancestors_normalise() {
        assert_eq!(normalize_root(Path::new("f:/")), "F:");
        assert_eq!(normalize_root(Path::new("F:/a/b/")), "F:\\a\\b");
        assert_eq!(ancestors("F:\\a\\b").collect::<Vec<_>>(), ["F:\\a", "F:"]);
        assert_eq!(verbatim("F:\\a"), "\\\\?\\F:\\a");
        assert_eq!(verbatim("rel\\a"), "rel\\a");
    }

    #[test]
    fn batch_follows_the_file_system() {
        let dir = std::env::temp_dir().join(format!("findwren-batch-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub\\x.txt"), b"12345").unwrap();
        let p = |s: &str| dir.join(s).to_string_lossy().to_string();
        let idx = FileIndex::new();
        idx.upsert(entry(&p("gone.txt"), true, 1));

        let batch = ChangeBatch { added: vec![p("sub"), p("gone.txt")], ..Default::default() };
        assert!(!idx.apply_batch(&batch).is_empty());
        assert!(idx.get(&p("gone.txt")).is_none(), "vanished path must be dropped");
        assert_eq!(idx.get(&p("sub\\x.txt")).expect("contents of a new folder").size, 5);
        assert!(idx.apply_batch(&batch).is_empty(), "nothing changed the second time");
        let old = ChangeBatch { removed: vec![p("sub")], ..Default::default() };
        assert!(idx.apply_batch(&old).is_empty(), "an outdated deletion must not touch what exists");
        std::fs::rename(dir.join("sub\\x.txt"), dir.join("sub\\X.txt")).unwrap();
        let case = ChangeBatch { removed: vec![p("sub\\x.txt")], added: vec![p("sub\\X.txt")], ..Default::default() };
        idx.apply_batch(&case);
        assert!(idx.get(&p("sub\\x.txt")).is_none() && idx.get(&p("sub\\X.txt")).is_some(), "only capitals changed");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Same tree and exclusions as measured on Everything 1.4.1.1032.
    #[test]
    fn exclusions_follow_everything() {
        let dir = std::env::temp_dir().join(format!("findwren-exclude-{}", std::process::id()));
        for f in ["ex1", "ex1-more", "wild_a", "wild_b", "slash", "byname", "sub\\byname", "keep\\EX1"] {
            std::fs::create_dir_all(dir.join(f)).unwrap();
            std::fs::write(dir.join(f).join("in.txt"), b"1").unwrap();
        }
        let base = dir.to_string_lossy().to_string();
        let exclude = [format!("{base}\\EX1"), format!("{base}/wild_*"), format!("{base}\\slash\\"), "byname".into(), String::new()];
        let idx = FileIndex::new();
        idx.set_use_mft(false);
        idx.build(&[dir.clone()], &exclude).unwrap();
        let listed = |idx: &FileIndex| {
            let all = ["ex1", "ex1\\in.txt", "ex1-more", "ex1-more\\in.txt", "wild_a", "wild_b\\in.txt", "slash", "slash\\in.txt", "byname", "sub", "sub\\byname", "sub\\byname\\in.txt", "keep\\EX1\\in.txt"];
            all.into_iter().filter(|p| idx.get(&format!("{base}\\{p}")).is_some()).collect::<Vec<_>>()
        };
        let expected = ["ex1-more", "ex1-more\\in.txt", "sub", "keep\\EX1\\in.txt"];
        assert_eq!(listed(&idx), expected);
        // Live changes obey the same rule.
        let added = ["ex1", "ex1\\in.txt", "wild_a", "slash", "byname", "sub\\byname\\in.txt"];
        let batch = ChangeBatch { added: added.iter().map(|p| format!("{base}\\{p}")).collect(), ..Default::default() };
        assert!(idx.apply_batch(&batch).is_empty());
        assert_eq!(listed(&idx), expected);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rescan_of_a_loaded_index_keeps_its_folder() {
        let dir = std::env::temp_dir().join(format!("findwren-rescan-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"1").unwrap();
        std::fs::write(dir.join("b.txt"), b"2").unwrap();
        let path = dir.join("a.txt").to_string_lossy().to_string();
        let idx = FileIndex::new(); // no roots, as after load()
        idx.upsert(entry(&path, true, 1));
        assert!(idx.apply_batch(&ChangeBatch { rescan: true, ..Default::default() }).rebuilt);
        assert_eq!(idx.len(), 2);
        assert!(FileIndex::new().apply_batch(&ChangeBatch { rescan: true, ..Default::default() }).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
