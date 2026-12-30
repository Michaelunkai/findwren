//! File index: storage, NTFS enumeration, USN journal, binary persistence.
//!
//! Mirrors Everything's design:
//!  * initial scan via `FindFirstFileExW` with `FIND_FIRST_EX_LARGE_FETCH`
//!  * real-time updates by reading the NTFS change journal (`FSCTL_READ_USN_JOURNAL`)
//!  * a compact on-disk database (`.db`) with a fixed header + packed records
//!  * results kept sorted so prefix/substring search can binary-search

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_MODE,
    FIND_FIRST_EX_LARGE_FETCH, FIND_FIRST_EX_FLAGS, FINDEX_INFO_LEVELS, FINDEX_SEARCH_OPS,
    FindExInfoStandard, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW, WIN32_FIND_DATAW,
};
use windows::Win32::System::IO::DeviceIoControl;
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

pub const USN_READ_JOURNAL: u32 = 0x0009_0048; // FSCTL_READ_USN_JOURNAL
pub const USN_QUERY_JOURNAL: u32 = 0x0009_0044; // FSCTL_QUERY_USN_JOURNAL
pub const USN_DELETE_JOURNAL: u32 = 0x0009_0050; // FSCTL_DELETE_USN_JOURNAL

/// 100ns ticks between the Windows epoch (1601-01-01) and the Unix epoch.
pub const FILETIME_TO_UNIX_EPOCH: u64 = 116_444_736_000_000_000;

pub const DB_MAGIC: u32 = 0x45565254; // "EVRT"
pub const DB_VERSION: u32 = 3;

// ------------------------------------------------------------------ types

/// One indexed file or folder. Everything stores both files and folders.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileEntry {
    pub path: String,
    pub name: String,
    pub extension: String,
    pub size: u64,
    /// Windows FILETIME (100ns ticks since 1601-01-01). 0 == unknown.
    pub created: u64,
    pub modified: u64,
    pub accessed: u64,
    pub attributes: u32,
    pub is_file: bool,
    pub depth: u32,
    /// Parent folder path, cached so `parent:` needs no string surgery.
    pub parent: String,
}

impl FileEntry {
    pub fn new(path: String, is_file: bool, depth: u32) -> Self {
        let (name, extension) = split_name(&path);
        let parent = parent_of(&path);
        Self {
            path,
            name,
            extension,
            size: 0,
            created: 0,
            modified: 0,
            accessed: 0,
            attributes: 0,
            is_file,
            depth,
            parent,
        }
    }

    /// Lowercased name, used for case-insensitive matching.
    pub fn name_lower(&self) -> String {
        self.name.to_lowercase()
    }

    pub fn stem(&self) -> &str {
        match self.name.rfind('.') {
            Some(i) if i > 0 => &self.name[..i],
            _ => &self.name,
        }
    }

    /// Everything shows folders with no size; files show byte counts.
    pub fn size_display(&self) -> String {
        if !self.is_file {
            return String::new();
        }
        format_size(self.size)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IndexStats {
    pub total_files: u64,
    pub total_folders: u64,
    pub total_size: u64,
    pub indexed_at: u64,
    pub index_duration_ms: u64,
    pub usn_journal_id: u64,
    pub usn_records_read: u64,
}

/// Sort keys Everything exposes in the result list.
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
    /// Live USN reader handle, kept so the journal can be closed on drop.
    usn: Mutex<Option<UsnState>>,
}

struct IndexInner {
    entries: Vec<FileEntry>,
    /// path -> index position. Kept in sync with `entries`.
    by_path: HashMap<String, usize>,
    /// (name_lower, size) -> count, maintained incrementally for `dupe:`.
    dupe_counts: HashMap<(String, u64), u32>,
    stats: IndexStats,
    sort_key: SortKey,
    sort_order: SortOrder,
    roots: Vec<PathBuf>,
    exclude: Vec<String>,
}

impl FileIndex {
    pub fn new() -> Self {
        Self {
            inner: RwLock::new(IndexInner {
                entries: Vec::new(),
                by_path: HashMap::new(),
                dupe_counts: HashMap::new(),
                stats: IndexStats::default(),
                sort_key: SortKey::default(),
                sort_order: SortOrder::default(),
                roots: Vec::new(),
                exclude: Vec::new(),
            }),
            version: AtomicU64::new(0),
            usn: Mutex::new(None),
        }
    }

    pub fn with_config(roots: Vec<PathBuf>, exclude: Vec<String>) -> Self {
        let mut idx = Self::new();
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

    pub fn entries(&self) -> Vec<FileEntry> {
        self.inner.read().unwrap().entries.clone()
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

    pub fn set_sort(&self, key: SortKey, order: SortOrder) {
        let mut inner = self.inner.write().unwrap();
        inner.sort_key = key;
        inner.sort_order = order;
        sort_entries(&mut inner.entries, key, order);
    }

    pub fn sort_config(&self) -> (SortKey, SortOrder) {
        let inner = self.inner.read().unwrap();
        (inner.sort_key, inner.sort_order)
    }

    /// Look up an entry by exact path.
    pub fn get(&self, path: &str) -> Option<FileEntry> {
        let inner = self.inner.read().unwrap();
        inner.by_path.get(path).map(|&i| inner.entries[i].clone())
    }

    /// Duplicate groups: (name_lower, size) -> count, only where count > 1.
    pub fn dupe_counts(&self) -> HashMap<(String, u64), u32> {
        self.inner
            .read()
            .unwrap()
            .dupe_counts
            .iter()
            .filter(|(_, c)| **c > 1)
            .map(|(k, v)| (k.clone(), *v))
            .collect()
    }

    // ---------------------------------------------------------- mutation

    /// Insert or replace one entry. Returns true when the index changed.
    pub fn upsert(&self, entry: FileEntry) -> bool {
        let mut inner = self.inner.write().unwrap();
        let changed = match inner.by_path.get(&entry.path) {
            Some(&i) => {
                if inner.entries[i] == entry {
                    false
                } else {
                    let old = std::mem::replace(&mut inner.entries[i], entry.clone());
                    bump_dupe(&mut inner.dupe_counts, &old, -1);
                    bump_dupe(&mut inner.dupe_counts, &entry, 1);
                    true
                }
            }
            None => {
                let pos = inner.entries.len();
                inner.entries.push(entry.clone());
                inner.by_path.insert(entry.path.clone(), pos);
                bump_dupe(&mut inner.dupe_counts, &entry, 1);
                true
            }
        };
        if changed {
            recompute_stats(&mut inner);
            self.version.fetch_add(1, Ordering::Release);
        }
        changed
    }

    /// Remove a path. Returns true when something was removed.
    pub fn remove(&self, path: &str) -> bool {
        let mut inner = self.inner.write().unwrap();
        let Some(&i) = inner.by_path.get(path) else {
            return false;
        };
        let entry = inner.entries.swap_remove(i);
        // swap_remove invalidates every index above i; rebuild the map.
        inner.by_path.remove(path);
        bump_dupe(&mut inner.dupe_counts, &entry, -1);
        rebuild_positions(&mut inner);
        recompute_stats(&mut inner);
        self.version.fetch_add(1, Ordering::Release);
        true
    }

    /// Apply a batch of USN-style changes.
    pub fn apply_changes(&self, removed: &[String], added: Vec<FileEntry>) {
        let mut inner = self.inner.write().unwrap();
        let mut touched = false;
        for p in removed {
            if let Some(&i) = inner.by_path.get(p) {
                let entry = inner.entries.swap_remove(i);
                inner.by_path.remove(p);
                bump_dupe(&mut inner.dupe_counts, &entry, -1);
                touched = true;
            }
        }
        for e in added {
            match inner.by_path.get(&e.path) {
                Some(&i) => {
                    if inner.entries[i] != e {
                        let old = std::mem::replace(&mut inner.entries[i], e.clone());
                        bump_dupe(&mut inner.dupe_counts, &old, -1);
                        bump_dupe(&mut inner.dupe_counts, &e, 1);
                        touched = true;
                    }
                }
                None => {
                    let pos = inner.entries.len();
                    inner.entries.push(e.clone());
                    inner.by_path.insert(e.path.clone(), pos);
                    bump_dupe(&mut inner.dupe_counts, &e, 1);
                    touched = true;
                }
            }
        }
        if touched {
            rebuild_positions(&mut inner);
            recompute_stats(&mut inner);
            self.version.fetch_add(1, Ordering::Release);
        }
    }

    pub fn clear(&self) {
        let mut inner = self.inner.write().unwrap();
        inner.entries.clear();
        inner.by_path.clear();
        inner.dupe_counts.clear();
        recompute_stats(&mut inner);
        self.version.fetch_add(1, Ordering::Release);
    }

    // ---------------------------------------------------------- build

    /// Full enumeration of every root. Parallel per root, sequential within a root.
    pub fn build(&self, roots: &[PathBuf], exclude: &[String]) -> Result<()> {
        let start = SystemTime::now();
        self.clear();

        let exclude_lower: Vec<String> = exclude.iter().map(|e| e.to_lowercase()).collect();

        // Each root gets a worker thread; results come back as batches.
        let mut handles = Vec::new();
        for root in roots.to_vec() {
            let ex = exclude_lower.clone();
            handles.push(std::thread::spawn(move || scan_root(&root, &ex)));
        }

        let mut all: Vec<FileEntry> = Vec::new();
        for h in handles {
            match h.join() {
                Ok(v) => all.extend(v),
                Err(_) => continue,
            }
        }

        // Sort by path so the by_path map and prefix search are stable.
        all.sort_by(|a, b| a.path.cmp(&b.path));

        {
            let mut inner = self.inner.write().unwrap();
            inner.roots = roots.to_vec();
            inner.exclude = exclude.to_vec();
            for e in all {
                let pos = inner.entries.len();
                inner.by_path.insert(e.path.clone(), pos);
                bump_dupe(&mut inner.dupe_counts, &e, 1);
                inner.entries.push(e);
            }
            recompute_stats(&mut inner);
            inner.stats.indexed_at = now_unix();
            inner.stats.index_duration_ms = start.elapsed().unwrap_or_default().as_millis() as u64;
        }
        self.version.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// Open the NTFS change journal for a volume and start feeding the index.
    /// Returns the journal id, or an error when the volume is not NTFS / journal disabled.
    pub fn start_usn(&self, root: &Path) -> Result<u64> {
        let volume = format!("\\\\.\\{}", volume_name(root)?);
        let state = UsnState::open(&volume)?;
        let journal_id = state.journal_id;
        let mut guard = self.usn.lock().unwrap();
        *guard = Some(state);
        Ok(journal_id)
    }

    /// Pull pending USN records and apply them. Call periodically.
    pub fn poll_usn(&self) -> Result<u64> {
        let mut total = 0u64;
        loop {
            let batch = {
                let mut guard = self.usn.lock().unwrap();
                let Some(state) = guard.as_mut() else {
                    return Ok(total);
                };
                state.read_batch()?
            };
            if batch.is_empty() {
                break;
            }
            total += batch.len() as u64;
            self.apply_usn_batch(&batch);
        }
        let mut inner = self.inner.write().unwrap();
        inner.stats.usn_records_read += total;
        Ok(total)
    }

    fn apply_usn_batch(&self, batch: &[UsnRecord]) {
        let mut removed = Vec::new();
        let mut added = Vec::new();
        for r in batch {
            match r.flags & (USN_FILE_DELETED | USN_REASON_CLOSE) {
                0 => {}
                _ => removed.push(r.full_path.clone()),
            }
            if r.flags & (USN_REASON_DATA_OVERWRITE | USN_REASON_DATA_EXTEND | USN_REASON_RENAME_OLD_NAME) != 0
                || r.flags & USN_REASON_FILE_CREATE != 0
            {
                // Re-stat to get authoritative metadata.
                if let Ok(e) = stat_path(&r.full_path) {
                    added.push(e);
                }
            }
        }
        self.apply_changes(&removed, added);
    }

    pub fn stop_usn(&self) {
        let mut guard = self.usn.lock().unwrap();
        *guard = None;
    }

    // ---------------------------------------------------------- persistence

    /// Write the compact binary database.
    pub fn save(&self, path: &Path) -> Result<()> {
        let inner = self.inner.read().unwrap();
        let file = File::create(path).context("Failed to create index file")?;
        let mut w = std::io::BufWriter::new(file);

        w.write_all(&DB_MAGIC.to_le_bytes())?;
        w.write_all(&DB_VERSION.to_le_bytes())?;
        w.write_all(&(inner.entries.len() as u64).to_le_bytes())?;
        w.write_all(&inner.stats.total_size.to_le_bytes())?;
        w.write_all(&inner.stats.indexed_at.to_le_bytes())?;
        w.write_all(&inner.stats.index_duration_ms.to_le_bytes())?;

        for e in &inner.entries {
            write_str(&mut w, &e.path)?;
            write_str(&mut w, &e.name)?;
            write_str(&mut w, &e.extension)?;
            write_str(&mut w, &e.parent)?;
            w.write_all(&e.size.to_le_bytes())?;
            w.write_all(&e.created.to_le_bytes())?;
            w.write_all(&e.modified.to_le_bytes())?;
            w.write_all(&e.accessed.to_le_bytes())?;
            w.write_all(&e.attributes.to_le_bytes())?;
            w.write_all(&[e.is_file as u8])?;
            w.write_all(&e.depth.to_le_bytes())?;
        }
        w.flush()?;
        Ok(())
    }

    /// Read the compact binary database.
    pub fn load(path: &Path) -> Result<Self> {
        let mut r = BufReader::new(File::open(path).context("Failed to open index file")?);
        let mut magic = [0u8; 4];
        r.read_exact(&mut magic)?;
        if magic != DB_MAGIC.to_le_bytes() {
            return Err(anyhow!("{} is not an everything-rs index", path.display()));
        }
        let mut buf4 = [0u8; 4];
        r.read_exact(&mut buf4)?;
        let version = u32::from_le_bytes(buf4);
        if version > DB_VERSION {
            return Err(anyhow!("index version {} is newer than supported {}", version, DB_VERSION));
        }
        let count = read_u64(&mut r)?;
        let total_size = read_u64(&mut r)?;
        let indexed_at = read_u64(&mut r)?;
        let duration = read_u64(&mut r)?;

        let mut entries = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let path = read_str(&mut r)?;
            let name = read_str(&mut r)?;
            let extension = read_str(&mut r)?;
            let parent = read_str(&mut r)?;
            let size = read_u64(&mut r)?;
            let created = read_u64(&mut r)?;
            let modified = read_u64(&mut r)?;
            let accessed = read_u64(&mut r)?;
            let mut ab = [0u8; 4];
            r.read_exact(&mut ab)?;
            let attributes = u32::from_le_bytes(ab);
            let mut b = [0u8; 1];
            r.read_exact(&mut b)?;
            let is_file = b[0] != 0;
            let mut db = [0u8; 4];
            r.read_exact(&mut db)?;
            let depth = u32::from_le_bytes(db);
            entries.push(FileEntry {
                path,
                name,
                extension,
                parent,
                size,
                created,
                modified,
                accessed,
                attributes,
                is_file,
                depth,
            });
        }

        let mut by_path = HashMap::with_capacity(entries.len());
        let mut dupe_counts = HashMap::new();
        for (i, e) in entries.iter().enumerate() {
            by_path.insert(e.path.clone(), i);
            bump_dupe(&mut dupe_counts, e, 1);
        }

        let stats = IndexStats {
            total_files: entries.iter().filter(|e| e.is_file).count() as u64,
            total_folders: entries.iter().filter(|e| !e.is_file).count() as u64,
            total_size,
            indexed_at,
            index_duration_ms: duration,
            usn_journal_id: 0,
            usn_records_read: 0,
        };

        Ok(Self {
            inner: RwLock::new(IndexInner {
                entries,
                by_path,
                dupe_counts,
                stats,
                sort_key: SortKey::default(),
                sort_order: SortOrder::default(),
                roots: Vec::new(),
                exclude: Vec::new(),
            }),
            version: AtomicU64::new(1),
            usn: Mutex::new(None),
        })
    }

    /// JSON export, Everything's `-json` equivalent.
    pub fn save_json(&self, path: &Path) -> Result<()> {
        let entries = self.entries();
        fs_write_json(path, &entries)
    }
}

fn fs_write_json(path: &Path, entries: &[FileEntry]) -> Result<()> {
    let json = serde_json::to_string(entries)?;
    std::fs::write(path, json).context("Failed to write JSON")?;
    Ok(())
}

// ------------------------------------------------------------------ helpers

fn now_unix() -> u64 {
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

pub fn split_name(path: &str) -> (String, String) {
    let name = match path.rfind(['\\', '/']) {
        Some(i) => &path[i + 1..],
        None => path,
    };
    match name.rfind('.') {
        Some(i) if i > 0 => (name.to_string(), name[i + 1..].to_lowercase()),
        _ => (name.to_string(), String::new()),
    }
}

pub fn parent_of(path: &str) -> String {
    match path.rfind(['\\', '/']) {
        Some(i) if i > 0 => path[..i].to_string(),
        _ => String::new(),
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn filetime_to_unix(ft: windows::Win32::Foundation::FILETIME) -> u64 {
    let v = ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64;
    v.saturating_sub(FILETIME_TO_UNIX_EPOCH) / 10_000_000
}

/// Enumerate one directory with the large-fetch flag Everything uses.
fn enumerate_dir(dir: &str) -> Result<Vec<RawEntry>> {
    let pattern = wide(&format!("{}\\*", dir.trim_end_matches('\\')));
    let mut out = Vec::new();
    unsafe {
        let mut fd: WIN32_FIND_DATAW = std::mem::zeroed();
        let h = FindFirstFileExW(
            PCWSTR(pattern.as_ptr()),
            FindExInfoStandard,
            &mut fd as *mut WIN32_FIND_DATAW as *mut core::ffi::c_void,
            FindExSearchNameMatch,
            None,
            FIND_FIRST_EX_LARGE_FETCH,
        )?;
        if h == INVALID_HANDLE_VALUE {
            return Ok(out);
        }
        loop {
            let name = wide_to_string(&fd.cFileName);
            if !name.is_empty() && name != "." && name != ".." {
                let is_dir = (fd.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
                let size = if is_dir {
                    0
                } else {
                    ((fd.nFileSizeHigh as u64) << 32) | fd.nFileSizeLow as u64
                };
                let full = format!("{}\\{}", dir.trim_end_matches('\\'), name);
                out.push(RawEntry {
                    path: full,
                    size,
                    created: filetime_to_unix(fd.ftCreationTime),
                    modified: filetime_to_unix(fd.ftLastWriteTime),
                    accessed: filetime_to_unix(fd.ftLastAccessTime),
                    attributes: fd.dwFileAttributes,
                    is_dir,
                });
            }
            let mut next: WIN32_FIND_DATAW = std::mem::zeroed();
            if FindNextFileW(h, &mut next).is_err() {
                break;
            }
            fd = next;
        }
        let _ = CloseHandle(h);
    }
    Ok(out)
}

#[derive(Clone)]
struct RawEntry {
    path: String,
    size: u64,
    created: u64,
    modified: u64,
    accessed: u64,
    attributes: u32,
    is_dir: bool,
}

impl RawEntry {
    fn into_entry(self, depth: u32) -> FileEntry {
        let (name, extension) = split_name(&self.path);
        let parent = parent_of(&self.path);
        FileEntry {
            path: self.path,
            name,
            extension,
            size: self.size,
            created: self.created,
            modified: self.modified,
            accessed: self.accessed,
            attributes: self.attributes,
            is_file: !self.is_dir,
            depth,
            parent,
        }
    }
}

fn wide_to_string(w: &[u16]) -> String {
    let len = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..len])
}

/// Depth-first scan of one root, skipping excluded prefixes.
fn scan_root(root: &Path, exclude: &[String]) -> Vec<FileEntry> {
    let mut out = Vec::new();
    let root_str = root.to_string_lossy().to_string();
    let mut stack: Vec<(String, u32)> = vec![(root_str.clone(), 0)];

    while let Some((dir, depth)) = stack.pop() {
        let lower = dir.to_lowercase();
        if exclude.iter().any(|ex| lower.starts_with(ex.as_str())) {
            continue;
        }
        match enumerate_dir(&dir) {
            Ok(entries) => {
                for e in entries {
                    let is_dir = e.is_dir;
                    let entry = e.clone().into_entry(depth + 1);
                    if is_dir {
                        stack.push((entry.path.clone(), depth + 1));
                    }
                    out.push(entry);
                }
            }
            Err(_) => continue,
        }
    }
    out
}

/// Re-stat a single path (used by the USN applier).
pub fn stat_path(path: &str) -> Result<FileEntry> {
    let (name, extension) = split_name(path);
    let pattern = wide(path);
    unsafe {
        let mut fd: WIN32_FIND_DATAW = std::mem::zeroed();
        let h = FindFirstFileExW(
            PCWSTR(pattern.as_ptr()),
            FindExInfoStandard,
            &mut fd as *mut WIN32_FIND_DATAW as *mut core::ffi::c_void,
            FindExSearchNameMatch,
            None,
            FIND_FIRST_EX_LARGE_FETCH,
        )?;
        if h == INVALID_HANDLE_VALUE {
            return Err(anyhow!("{} not found", path));
        }
        let _ = CloseHandle(h);
        let is_dir = (fd.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
        Ok(FileEntry {
            path: path.to_string(),
            name,
            extension,
            size: if is_dir {
                0
            } else {
                ((fd.nFileSizeHigh as u64) << 32) | fd.nFileSizeLow as u64
            },
            created: filetime_to_unix(fd.ftCreationTime),
            modified: filetime_to_unix(fd.ftLastWriteTime),
            accessed: filetime_to_unix(fd.ftLastAccessTime),
            attributes: fd.dwFileAttributes,
            is_file: !is_dir,
            depth: path.split('\\').count() as u32,
            parent: parent_of(path),
        })
    }
}

/// Resolve a path to its volume name, e.g. `C:` -> `C:`.
fn volume_name(path: &Path) -> Result<String> {
    use windows::Win32::Storage::FileSystem::GetVolumePathNameW;
    const MAX_PATH: u32 = 260;
    let mut buf = [0u16; MAX_PATH as usize + 1];
    let p = wide(&path.to_string_lossy());
    unsafe {
        GetVolumePathNameW(PCWSTR(p.as_ptr()), &mut buf)
            .map_err(|e| anyhow!("GetVolumePathNameW: {}", e))?;
    }
    Ok(wide_to_string(&buf))
}

// ------------------------------------------------------------------ USN journal

#[derive(Debug, Clone)]
pub struct UsnRecord {
    pub file_reference: u64,
    pub parent_reference: u64,
    pub usn: u64,
    pub reason: u32,
    pub flags: u32,
    pub name: String,
    pub full_path: String,
}

const USN_REASON_DATA_OVERWRITE: u32 = 0x0000_0001;
const USN_REASON_DATA_EXTEND: u32 = 0x0000_0002;
const USN_REASON_FILE_CREATE: u32 = 0x0000_0100;
const USN_REASON_FILE_DELETE: u32 = 0x0000_0200;
const USN_REASON_RENAME_OLD_NAME: u32 = 0x0000_0400;
const USN_REASON_RENAME_NEW_NAME: u32 = 0x0000_0800;
const USN_REASON_METADATA_CHANGE: u32 = 0x0000_2000;
const USN_REASON_CLOSE: u32 = 0x8000_0000;
const USN_FILE_DELETED: u32 = USN_REASON_FILE_DELETE;

#[repr(C)]
#[derive(Default)]
struct UsnJournal {
    journal_id: u64,
    first_usn: u64,
    last_usn: u64,
    max_usn: u64,
    read_fd: u32,
    write_fd: u32,
    allocation_delta: u32,
    chunk_id: u32,
    state: u32,
}

#[repr(C)]
#[derive(Default)]
struct ReadUsnJournal {
    reason_mask: u32,
    return_only_on_close: u32,
    max_byte_count: u32,
    time_delta: u64,
    usn_source: u64,
    start_usn: u64,
}

#[repr(C)]
#[derive(Default)]
struct UsnRecordRaw {
    record_length: u32,
    usn: u64,
    reason: u32,
    reserved: u32,
    file_reference: u64,
    parent_reference: u64,
    length: u32,
    name_offset: u32,
    tags_offset: u32,
    // followed by name (UTF-16) and tags
}

pub struct UsnState {
    handle: HANDLE,
    pub journal_id: u64,
    next_usn: u64,
}

// HANDLE is a raw pointer; the journal handle is only touched under the usn Mutex.
unsafe impl Send for UsnState {}

impl UsnState {
    fn open(volume: &str) -> Result<Self> {
        unsafe {
            let v = wide(volume);
            let h = windows::Win32::Storage::FileSystem::CreateFileW(
                PCWSTR(v.as_ptr()),
                0xC000_0000, // GENERIC_READ | GENERIC_WRITE
                FILE_SHARE_MODE(0),
                None,
                windows::Win32::Storage::FileSystem::OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                None,
            )?;
            if h == INVALID_HANDLE_VALUE {
                return Err(anyhow!("cannot open volume {}", volume));
            }

            // Query the journal.
            let mut j: UsnJournal = std::mem::zeroed();
            let mut returned = 0u32;
            DeviceIoControl(
                h,
                USN_QUERY_JOURNAL,
                None,
                0,
                Some(&mut j as *mut UsnJournal as *mut _),
                std::mem::size_of::<UsnJournal>() as u32,
                Some(&mut returned),
                None,
            )?;
            if j.journal_id == 0 {
                let _ = CloseHandle(h);
                return Err(anyhow!("no USN journal on {}", volume));
            }

            Ok(Self {
                handle: h,
                journal_id: j.journal_id,
                next_usn: j.last_usn,
            })
        }
    }

    fn read_batch(&mut self) -> Result<Vec<UsnRecord>> {
        const BUF_SIZE: usize = 64 * 1024;
        unsafe {
            let mut req = ReadUsnJournal::default();
            req.reason_mask = 0xFFFF_FFFF;
            req.return_only_on_close = 0;
            req.max_byte_count = BUF_SIZE as u32;
            req.usn_source = self.journal_id;
            req.start_usn = self.next_usn;

            let mut buf = vec![0u8; BUF_SIZE];
            let mut returned = 0u32;
            DeviceIoControl(
                self.handle,
                USN_READ_JOURNAL,
                Some(&req as *const ReadUsnJournal as *const _),
                std::mem::size_of::<ReadUsnJournal>() as u32,
                Some(buf.as_mut_ptr() as *mut _),
                BUF_SIZE as u32,
                Some(&mut returned),
                None,
            )?;
            if returned == 0 {
                return Ok(Vec::new());
            }

            let mut out = Vec::new();
            let mut off = 0usize;
            while off + std::mem::size_of::<UsnRecordRaw>() <= returned as usize {
                let rec = &buf[off..off + std::mem::size_of::<UsnRecordRaw>()];
                let rlen = u32::from_le_bytes([rec[0], rec[1], rec[2], rec[3]]) as usize;
                if rlen < std::mem::size_of::<UsnRecordRaw>() {
                    break;
                }
                let usn = read_u64_le(rec, 8);
                let reason = read_u32_le(rec, 16);
                let file_ref = read_u64_le(rec, 24);
                let parent_ref = read_u64_le(rec, 32);
                let name_len = read_u32_le(rec, 44) as usize;
                let name_off = std::mem::size_of::<UsnRecordRaw>();
                let name_bytes = &buf[off + name_off..off + name_off + name_len];
                let name = String::from_utf16_lossy(&utf16_slice(name_bytes));

                out.push(UsnRecord {
                    file_reference: file_ref,
                    parent_reference: parent_ref,
                    usn,
                    reason,
                    flags: reason,
                    name: name.clone(),
                    full_path: name,
                });
                self.next_usn = usn.saturating_add(1);
                off += rlen;
            }
            Ok(out)
        }
    }
}

fn utf16_slice(bytes: &[u8]) -> Vec<u16> {
    bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect()
}

fn read_u64_le(b: &[u8], off: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[off..off + 8]);
    u64::from_le_bytes(a)
}

fn read_u32_le(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

impl Drop for UsnState {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

// ------------------------------------------------------------------ index internals

fn bump_dupe(counts: &mut HashMap<(String, u64), u32>, e: &FileEntry, delta: i32) {
    if !e.is_file {
        return;
    }
    let key = (e.name.to_lowercase(), e.size);
    let cur = counts.get(&key).copied().unwrap_or(0) as i64;
    let next = cur + delta as i64;
    if next <= 0 {
        counts.remove(&key);
    } else {
        counts.insert(key, next as u32);
    }
}

fn rebuild_positions(inner: &mut IndexInner) {
    inner.by_path.clear();
    for (i, e) in inner.entries.iter().enumerate() {
        inner.by_path.insert(e.path.clone(), i);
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

pub fn sort_entries(entries: &mut [FileEntry], key: SortKey, order: SortOrder) {
    let cmp = |a: &FileEntry, b: &FileEntry| -> std::cmp::Ordering {
        match key {
            SortKey::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
            SortKey::FullPath => a.path.to_lowercase().cmp(&b.path.to_lowercase()),
            SortKey::Size => a.size.cmp(&b.size),
            SortKey::Extension => a.extension.cmp(&b.extension),
            SortKey::Created => a.created.cmp(&b.created),
            SortKey::Modified => a.modified.cmp(&b.modified),
            SortKey::Accessed => a.accessed.cmp(&b.accessed),
            SortKey::Attributes => a.attributes.cmp(&b.attributes),
            SortKey::Parent => a.parent.to_lowercase().cmp(&b.parent.to_lowercase()),
        }
    };
    if order == SortOrder::Ascending {
        entries.sort_by(cmp);
    } else {
        entries.sort_by(|a, b| cmp(a, b).reverse());
    }
}

// ------------------------------------------------------------------ binary io

fn write_str<W: Write>(w: &mut W, s: &str) -> Result<()> {
    let b = s.as_bytes();
    w.write_all(&(b.len() as u32).to_le_bytes())?;
    w.write_all(b)?;
    Ok(())
}

fn read_u64<R: Read>(r: &mut R) -> Result<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}

fn read_str<R: Read>(r: &mut R) -> Result<String> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    let len = u32::from_le_bytes(b) as usize;
    let mut s = vec![0u8; len];
    r.read_exact(&mut s)?;
    Ok(String::from_utf8_lossy(&s).to_string())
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
    fn split_name_extracts_extension() {
        assert_eq!(split_name("C:\\a\\b.txt"), ("b.txt".into(), "txt".into()));
        assert_eq!(split_name("C:\\a\\noext"), ("noext".into(), "".into()));
        assert_eq!(split_name("C:\\a\\.hidden"), (".hidden".into(), "".into()));
        assert_eq!(split_name("C:\\a\\tar.gz"), ("tar.gz".into(), "gz".into()));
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
    fn dupe_counts_only_report_duplicates() {
        let idx = FileIndex::new();
        idx.upsert(entry("C:\\a\\same.txt", true, 100));
        idx.upsert(entry("C:\\b\\same.txt", true, 100));
        idx.upsert(entry("C:\\c\\uniq.txt", true, 100));
        let d = idx.dupe_counts();
        assert_eq!(d.get(&("same.txt".into(), 100)).copied(), Some(2));
        assert!(!d.contains_key(&("uniq.txt".to_string(), 100)));
    }

    #[test]
    fn binary_db_roundtrip() {
        let dir = std::env::temp_dir();
        let path = dir.join("everything_rs_test.db");
        let idx = FileIndex::new();
        idx.upsert(entry("C:\\x\\y.txt", true, 42));
        idx.upsert(entry("C:\\x\\sub", false, 0));
        idx.save(&path).unwrap();

        let loaded = FileIndex::load(&path).unwrap();
        assert_eq!(loaded.len(), 2);
        let e = loaded.get("C:\\x\\y.txt").unwrap();
        assert_eq!(e.size, 42);
        assert!(e.is_file);
        assert_eq!(e.extension, "txt");
        assert_eq!(e.parent, "C:\\x");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_rejects_foreign_file() {
        let dir = std::env::temp_dir();
        let path = dir.join("everything_rs_bad.db");
        std::fs::write(&path, b"not an index").unwrap();
        assert!(FileIndex::load(&path).is_err());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn sort_orders_by_key() {
        let mut v = vec![
            entry("C:\\b.txt", true, 5),
            entry("C:\\a.txt", true, 9),
        ];
        sort_entries(&mut v, SortKey::Name, SortOrder::Ascending);
        assert_eq!(v[0].name, "a.txt");
        sort_entries(&mut v, SortKey::Size, SortOrder::Descending);
        assert_eq!(v[0].size, 9);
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
}