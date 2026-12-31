//! Direct NTFS access: MFT enumeration, file records, USN journal replay.
//!
//! Names and the directory tree come from `FSCTL_ENUM_USN_DATA`. USN records
//! carry no size or timestamps, so those come from the MFT file records
//! (`FSCTL_GET_NTFS_FILE_RECORD`), which also hold the extra names of
//! hard-linked files. Records come out of the NTFS cache that enumeration has
//! just filled; reading the raw `$MFT` extents was disk bound and slower.
//!
//! All ioctl inputs are built as byte arrays: `repr(C)` structs would be padded
//! to 32 and 48 bytes, not the 28 and 44 bytes specified in HANDOFF section 10.

use anyhow::{Result, anyhow};
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::mem::ManuallyDrop;
use std::os::windows::fs::OpenOptionsExt;
use std::sync::{Condvar, Mutex};
use std::os::windows::io::AsRawHandle;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::GetVolumeInformationW;
use windows::Win32::System::IO::DeviceIoControl;
use windows::core::PCWSTR;

pub const FSCTL_ENUM_USN_DATA: u32 = 0x0009_00B3;
pub const FSCTL_READ_USN_JOURNAL: u32 = 0x0009_00BB;
pub const FSCTL_QUERY_USN_JOURNAL: u32 = 0x0009_00F4;
pub const FSCTL_CREATE_USN_JOURNAL: u32 = 0x0009_00E7;
/// CTL_CODE(FILE_DEVICE_FILE_SYSTEM, 25, METHOD_BUFFERED, FILE_ANY_ACCESS)
pub const FSCTL_GET_NTFS_VOLUME_DATA: u32 = 0x0009_0064;
/// CTL_CODE(FILE_DEVICE_FILE_SYSTEM, 26, METHOD_BUFFERED, FILE_ANY_ACCESS)
pub const FSCTL_GET_NTFS_FILE_RECORD: u32 = 0x0009_0068;

pub const ERROR_HANDLE_EOF: u32 = 38;
pub const ERROR_INVALID_PARAMETER: u32 = 87;
pub const ERROR_JOURNAL_NOT_ACTIVE: u32 = 1179;
pub const ERROR_INVALID_USER_BUFFER: u32 = 1784;

pub const USN_REASON_FILE_CREATE: u32 = 0x0000_0100;
pub const USN_REASON_FILE_DELETE: u32 = 0x0000_0200;
pub const USN_REASON_RENAME_OLD_NAME: u32 = 0x0000_1000;
pub const USN_REASON_RENAME_NEW_NAME: u32 = 0x0000_2000;

pub const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
pub const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

/// Low 48 bits of a file reference are the MFT record number; the high 16 bits
/// are a sequence number.
pub const FRN_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;
/// MFT record number of the volume root directory.
pub const ROOT_RECORD: u64 = 5;
/// Records below this are NTFS metafiles ($MFT, $LogFile, ...) plus the root.
const FIRST_USER_RECORD: u64 = 16;

fn u16_at(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

fn utf16le(b: &[u8]) -> String {
    let units: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    String::from_utf16_lossy(&units)
}

/// A directory reparse point that redirects elsewhere (junction, mount point,
/// symlink). Cloud-storage folders are reparse points too, but hold real
/// children, so only the "name surrogate" tag bit counts. An unknown tag (0) is
/// treated as a junction.
pub fn is_junction(attributes: u32, reparse_tag: u32) -> bool {
    attributes & FILE_ATTRIBUTE_DIRECTORY != 0
        && attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        && (reparse_tag == 0 || reparse_tag & 0x2000_0000 != 0)
}

// ------------------------------------------------------------------ ioctl inputs

/// 28-byte MFT_ENUM_DATA input.
pub fn enum_input_28(start: u64) -> [u8; 28] {
    let mut b = [0u8; 28];
    b[0..8].copy_from_slice(&start.to_le_bytes());
    b[8..16].copy_from_slice(&0i64.to_le_bytes());
    b[16..24].copy_from_slice(&i64::MAX.to_le_bytes());
    b[24..26].copy_from_slice(&2u16.to_le_bytes());
    b[26..28].copy_from_slice(&3u16.to_le_bytes());
    b
}

/// 36-byte fallback input (HANDOFF 10.2: u32 versions, MaxRecordsCount at 32).
pub fn enum_input_36(start: u64) -> [u8; 36] {
    let mut b = [0u8; 36];
    b[0..24].copy_from_slice(&enum_input_28(start)[0..24]);
    b[24..28].copy_from_slice(&2u32.to_le_bytes());
    b[28..32].copy_from_slice(&3u32.to_le_bytes());
    b[32..36].copy_from_slice(&0u32.to_le_bytes());
    b
}

/// 44-byte READ_USN_JOURNAL_DATA_V1 input; returns immediately when no data.
pub fn read_journal_input(start_usn: i64, journal_id: u64) -> [u8; 44] {
    let mut b = [0u8; 44];
    b[0..8].copy_from_slice(&start_usn.to_le_bytes());
    b[8..12].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    b[12..16].copy_from_slice(&0u32.to_le_bytes());
    b[16..24].copy_from_slice(&0u64.to_le_bytes());
    b[24..32].copy_from_slice(&0u64.to_le_bytes());
    b[32..40].copy_from_slice(&journal_id.to_le_bytes());
    b[40..42].copy_from_slice(&2u16.to_le_bytes());
    b[42..44].copy_from_slice(&2u16.to_le_bytes());
    b
}

#[derive(Debug, PartialEq, Eq)]
pub enum EnumStep {
    /// Clean end of enumeration.
    Done,
    /// Wrong input struct size: retry with the 36-byte layout.
    RetryLarge,
    Fail,
}

pub fn classify_enum_error(code: u32, already_large: bool) -> EnumStep {
    match code {
        ERROR_HANDLE_EOF => EnumStep::Done,
        ERROR_INVALID_USER_BUFFER | ERROR_INVALID_PARAMETER if !already_large => EnumStep::RetryLarge,
        _ => EnumStep::Fail,
    }
}

// ------------------------------------------------------------------ USN records

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsnRecord {
    pub frn: u64,
    pub parent_frn: u64,
    pub usn: i64,
    pub timestamp: u64,
    pub reason: u32,
    pub attributes: u32,
    pub name: String,
}

/// Decode the USN_RECORD_V2 at the start of `b`. None if malformed or not V2.
pub fn decode_usn_record_v2(b: &[u8]) -> Option<UsnRecord> {
    if b.len() < 60 {
        return None;
    }
    let len = u32_at(b, 0) as usize;
    if len < 60 || len > b.len() || u16_at(b, 4) != 2 {
        return None;
    }
    let name_len = u16_at(b, 56) as usize;
    let name_off = u16_at(b, 58) as usize;
    if name_len % 2 != 0 || name_off < 60 || name_off + name_len > len {
        return None;
    }
    Some(UsnRecord {
        frn: u64_at(b, 8),
        parent_frn: u64_at(b, 16),
        usn: u64_at(b, 24) as i64,
        timestamp: u64_at(b, 32),
        reason: u32_at(b, 40),
        attributes: u32_at(b, 52),
        name: utf16le(&b[name_off..name_off + name_len]),
    })
}

/// Walk an ioctl output buffer: 8-byte cursor, then records. Undecodable
/// records are skipped by length. Returns the cursor and the skipped count.
pub fn parse_usn_buffer(out: &[u8], mut sink: impl FnMut(UsnRecord)) -> (u64, usize) {
    if out.len() < 8 {
        return (0, 0);
    }
    let mut skipped = 0;
    let mut off = 8;
    while off + 4 <= out.len() {
        let len = u32_at(out, off) as usize;
        if len == 0 || off + len > out.len() {
            break;
        }
        match decode_usn_record_v2(&out[off..off + len]) {
            Some(r) => sink(r),
            None => skipped += 1,
        }
        off += len;
    }
    (u64_at(out, 0), skipped)
}

// ------------------------------------------------------------------ volume handle

pub struct Volume {
    file: ManuallyDrop<File>,
    /// Goes back to `LENT` instead of being closed.
    lent: bool,
    pub letter: char,
}

/// Volume handles opened by the elevated helper for this process. Several per
/// volume, because calls on one handle run one after the other.
static LENT: Mutex<BTreeMap<char, Vec<File>>> = Mutex::new(BTreeMap::new());
static RETURNED: Condvar = Condvar::new();
/// Handles per volume: the scan threads, the tree and the journal reader.
pub const LENT_HANDLES: usize = WORKERS as usize + 2;

pub fn lend(letter: char, handles: Vec<File>) {
    LENT.lock().unwrap().insert(letter, handles);
}

pub fn is_lent(letter: char) -> bool {
    LENT.lock().unwrap().contains_key(&letter)
}

/// Open a volume with just enough access for the ioctls.
pub fn open_volume(letter: char) -> Result<File> {
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    const FILE_READ_DATA: u32 = 1;
    let path = format!("\\\\.\\{letter}:");
    std::fs::OpenOptions::new()
        .access_mode(SYNCHRONIZE | FILE_READ_ATTRIBUTES | FILE_READ_DATA)
        .open(&path)
        .map_err(|e| anyhow!("cannot open {path}: {e}"))
}

impl Drop for Volume {
    fn drop(&mut self) {
        let file = unsafe { ManuallyDrop::take(&mut self.file) };
        if self.lent {
            LENT.lock().unwrap().entry(self.letter).or_default().push(file);
            RETURNED.notify_one();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JournalInfo {
    pub id: u64,
    pub next_usn: i64,
}

/// `X:\`, `X:/` or `X:` -> `X`.
pub fn volume_letter(root: &str) -> Option<char> {
    let mut c = root.chars();
    let letter = c.next().filter(char::is_ascii_alphabetic)?;
    match c.as_str() {
        ":" | ":\\" | ":/" => Some(letter.to_ascii_uppercase()),
        _ => None,
    }
}

pub fn is_ntfs(letter: char) -> bool {
    let root: Vec<u16> = format!("{letter}:\\\0").encode_utf16().collect();
    let mut fs = [0u16; 64];
    let ok = unsafe {
        GetVolumeInformationW(PCWSTR(root.as_ptr()), None, None, None, None, Some(&mut fs))
    };
    ok.is_ok() && String::from_utf16_lossy(&fs).trim_end_matches('\0') == "NTFS"
}

impl Volume {
    /// Needs administrator rights, or handles lent by the helper.
    pub fn open(letter: char) -> Result<Self> {
        let lent = {
            let mut lent = LENT.lock().unwrap();
            // All of a volume's handles may be busy for a moment.
            loop {
                match lent.get_mut(&letter) {
                    Some(free) if free.is_empty() => lent = RETURNED.wait(lent).unwrap(),
                    Some(free) => break free.pop(),
                    None => break None,
                }
            }
        };
        let (file, lent) = match lent {
            Some(f) => (f, true),
            None => (open_volume(letter)?, false),
        };
        Ok(Self { file: ManuallyDrop::new(file), lent, letter })
    }

    /// Size, times and tag of one record, when it still belongs to `frn`.
    pub fn record(&self, frn: u64) -> Option<Meta> {
        let number = frn & FRN_MASK;
        let mut out = vec![0u8; 12 + 4096];
        let n = self.ioctl(FSCTL_GET_NTFS_FILE_RECORD, &number.to_le_bytes(), &mut out).ok()?;
        let (found, rec) = split_file_record(&mut out[..n])?;
        let mut part = MftPart { first: number, meta: vec![Meta::default()], ..Default::default() };
        part.add_record(found, rec);
        (found == number).then(|| part.meta[0]).filter(|m| m.in_use && m.sequence == (frn >> 48) as u16)
    }

    /// Bytes returned, or the Win32 error code.
    fn ioctl(&self, code: u32, input: &[u8], out: &mut [u8]) -> std::result::Result<usize, u32> {
        let mut returned = 0u32;
        let r = unsafe {
            DeviceIoControl(
                HANDLE(self.file.as_raw_handle()),
                code,
                Some(input.as_ptr() as *const _),
                input.len() as u32,
                Some(out.as_mut_ptr() as *mut _),
                out.len() as u32,
                Some(&mut returned),
                None,
            )
        };
        r.map(|_| returned as usize).map_err(|e| e.code().0 as u32 & 0xFFFF)
    }

    /// Journal id and position; creates the journal when the volume has none.
    pub fn journal(&self) -> Result<JournalInfo> {
        let mut out = [0u8; 80];
        let mut r = self.ioctl(FSCTL_QUERY_USN_JOURNAL, &[], &mut out);
        if r == Err(ERROR_JOURNAL_NOT_ACTIVE) {
            let mut input = [0u8; 16];
            input[0..8].copy_from_slice(&(32u64 << 20).to_le_bytes()); // MaximumSize
            input[8..16].copy_from_slice(&(4u64 << 20).to_le_bytes()); // AllocationDelta
            self.ioctl(FSCTL_CREATE_USN_JOURNAL, &input, &mut [])
                .map_err(|e| anyhow!("{}: create USN journal failed (error {e})", self.letter))?;
            r = self.ioctl(FSCTL_QUERY_USN_JOURNAL, &[], &mut out);
        }
        match r {
            Ok(n) if n >= 56 => Ok(JournalInfo { id: u64_at(&out, 0), next_usn: u64_at(&out, 16) as i64 }),
            Ok(n) => Err(anyhow!("{}: short USN journal reply ({n} bytes)", self.letter)),
            Err(e) => Err(anyhow!("{}: query USN journal failed (error {e})", self.letter)),
        }
    }

    /// Every file and directory on the volume; with `metadata` also what the
    /// file records add. Several threads each take a range of record numbers.
    pub fn scan(&self, metadata: bool) -> Result<(Vec<UsnRecord>, MftData)> {
        let mut vd = [0u8; 96];
        let n = self
            .ioctl(FSCTL_GET_NTFS_VOLUME_DATA, &[], &mut vd)
            .map_err(|e| anyhow!("{}: NTFS volume data failed (error {e})", self.letter))?;
        let (rec_size, valid_len) = (u32_at(&vd, 48) as usize, u64_at(&vd, 56));
        if n < 96 || rec_size < 512 {
            return Err(anyhow!("{}: unexpected NTFS geometry", self.letter));
        }
        let slots = valid_len / rec_size as u64;
        let step = slots.div_ceil(WORKERS);
        let parts = std::thread::scope(|s| {
            let workers: Vec<_> = (0..WORKERS)
                .map(|i| {
                    let (start, end) = (i * step, ((i + 1) * step).min(slots));
                    s.spawn(move || -> Result<_> {
                        let vol = Volume::open(self.letter)?;
                        // The last range is open: the MFT may be growing.
                        let names = vol.enumerate_range(start, if i + 1 == WORKERS { u64::MAX } else { end })?;
                        let part = if metadata { vol.read_records(start, end, rec_size)? } else { MftPart::default() };
                        Ok((names, part))
                    })
                })
                .collect();
            workers
                .into_iter()
                .map(|w| w.join().map_err(|_| anyhow!("MFT thread panicked"))?)
                .collect::<Result<Vec<_>>>()
        })?;

        let mut records = Vec::new();
        let mut skipped = 0;
        let mut data = MftData::default();
        let mut late = Vec::new();
        for ((names, bad), part) in parts {
            records.extend(names);
            skipped += bad;
            data.meta.extend(part.meta);
            data.links.extend(part.links);
            late.extend(part.late);
        }
        data.apply_late(&late);
        if records.is_empty() {
            return Err(anyhow!("{}: no V2 records in MFT enumeration ({skipped} skipped)", self.letter));
        }
        Ok((records, data))
    }

    /// Records numbered `start..end`, and how many could not be decoded.
    fn enumerate_range(&self, mut start: u64, end: u64) -> Result<(Vec<UsnRecord>, usize)> {
        let mut out = vec![0u8; 1 << 20];
        let mut large = false;
        let mut records = Vec::new();
        let mut skipped = 0;
        loop {
            let r = if large {
                self.ioctl(FSCTL_ENUM_USN_DATA, &enum_input_36(start), &mut out)
            } else {
                self.ioctl(FSCTL_ENUM_USN_DATA, &enum_input_28(start), &mut out)
            };
            let n = match r {
                Ok(n) => n,
                Err(code) => match classify_enum_error(code, large) {
                    EnumStep::Done => break,
                    EnumStep::RetryLarge => {
                        large = true;
                        continue;
                    }
                    EnumStep::Fail => {
                        return Err(anyhow!("{}: MFT enumeration failed (error {code})", self.letter));
                    }
                },
            };
            if n <= 8 {
                break;
            }
            let (next, bad) = parse_usn_buffer(&out[..n], |r| {
                if r.frn & FRN_MASK < end {
                    records.push(r);
                }
            });
            skipped += bad;
            if next == 0 || next == start || next & FRN_MASK >= end {
                break;
            }
            start = next;
        }
        Ok((records, skipped))
    }

    /// Journal records from `from` on. Returns the next position; never blocks.
    pub fn read_journal(&self, id: u64, from: i64, sink: impl FnMut(UsnRecord)) -> Result<i64> {
        let mut out = vec![0u8; 256 * 1024];
        let n = self
            .ioctl(FSCTL_READ_USN_JOURNAL, &read_journal_input(from, id), &mut out)
            .map_err(|e| anyhow!("{}: read USN journal failed (error {e})", self.letter))?;
        if n < 8 {
            return Ok(from);
        }
        Ok(parse_usn_buffer(&out[..n], sink).0 as i64)
    }

    /// File records `start..end`. The ioctl answers with the nearest record in
    /// use at or below the one asked for, so walking down visits only those.
    fn read_records(&self, start: u64, end: u64, rec_size: usize) -> Result<MftPart> {
        let mut part = MftPart { first: start, meta: vec![Meta::default(); (end.max(start) - start) as usize], ..Default::default() };
        let mut out = vec![0u8; 12 + rec_size];
        let mut at = end;
        while at > start {
            let n = self
                .ioctl(FSCTL_GET_NTFS_FILE_RECORD, &(at - 1).to_le_bytes(), &mut out)
                .map_err(|e| anyhow!("{}: read file record {} failed (error {e})", self.letter, at - 1))?;
            let Some((number, rec)) = split_file_record(&mut out[..n]) else {
                return Err(anyhow!("{}: malformed file record reply", self.letter));
            };
            if number >= at || number < start {
                break;
            }
            part.add_record(number, rec);
            at = number;
        }
        Ok(part)
    }
}

// ------------------------------------------------------------------ $MFT records

const WORKERS: u64 = 8;

/// NTFS_FILE_RECORD_OUTPUT_BUFFER: reference i64 @0, length u32 @8, record @12.
fn split_file_record(out: &mut [u8]) -> Option<(u64, &mut [u8])> {
    if out.len() < 12 {
        return None;
    }
    let (number, len) = (u64_at(out, 0) & FRN_MASK, u32_at(out, 8) as usize);
    Some((number, out.get_mut(12..12 + len)?))
}

/// Times are raw FILETIMEs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Meta {
    pub in_use: bool,
    pub sequence: u16,
    pub size: u64,
    pub created: u64,
    pub modified: u64,
    pub accessed: u64,
    pub reparse_tag: u32,
}

#[derive(Default)]
pub struct MftData {
    /// Indexed by MFT record number.
    pub meta: Vec<Meta>,
    /// (record, parent record, name) for files that may have several names.
    pub links: Vec<(u64, u64, String)>,
}

/// Undo the update-sequence protection, if still in place: cached records
/// usually come with it already removed.
fn apply_fixups(rec: &mut [u8]) {
    let (off, count) = (u16_at(rec, 4) as usize, u16_at(rec, 6) as usize);
    if count == 0 || off + count * 2 > rec.len() || (count - 1) * 512 > rec.len() {
        return;
    }
    let ends = |i: usize| i * 512 - 2..i * 512;
    if (1..count).all(|i| rec[ends(i)] == rec[off..off + 2]) {
        for i in 1..count {
            rec.copy_within(off + i * 2..off + i * 2 + 2, i * 512 - 2);
        }
    }
}

/// Attribute slices of a fixed-up file record.
fn attributes(rec: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut off = u16_at(rec, 0x14) as usize;
    std::iter::from_fn(move || {
        if off + 24 > rec.len() || u32_at(rec, off) == 0xFFFF_FFFF {
            return None;
        }
        let len = u32_at(rec, off + 4) as usize;
        if len < 24 || off + len > rec.len() {
            return None;
        }
        let a = &rec[off..off + len];
        off += len;
        Some(a)
    })
}

fn resident(a: &[u8]) -> Option<&[u8]> {
    if a[8] != 0 {
        return None;
    }
    let (len, off) = (u32_at(a, 0x10) as usize, u16_at(a, 0x14) as usize);
    a.get(off..off.checked_add(len)?)
}

const ATTR_STANDARD_INFORMATION: u32 = 0x10;
const ATTR_LIST: u32 = 0x20;
const ATTR_FILE_NAME: u32 = 0x30;
const ATTR_DATA: u32 = 0x80;
const ATTR_REPARSE_POINT: u32 = 0xC0;
const NAMESPACE_DOS: u8 = 2;

impl MftData {
    /// Metadata for a full file reference; None when unknown or stale.
    pub fn get(&self, frn: u64) -> Option<&Meta> {
        self.meta
            .get((frn & FRN_MASK) as usize)
            .filter(|m| m.in_use && m.sequence == (frn >> 48) as u16)
    }

    fn apply_late(&mut self, late: &[Late]) {
        for l in late {
            if let Some(m) = self.meta.get_mut(l.owner as usize) {
                m.size = l.size.unwrap_or(m.size);
                m.reparse_tag = l.reparse_tag.unwrap_or(m.reparse_tag);
            }
        }
    }
}

/// Attributes found in an extension record, for the file that owns it.
#[derive(Debug, Default)]
struct Late {
    owner: u64,
    size: Option<u64>,
    reparse_tag: Option<u32>,
}

/// What one worker read.
#[derive(Default)]
struct MftPart {
    first: u64,
    meta: Vec<Meta>,
    late: Vec<Late>,
    links: Vec<(u64, u64, String)>,
}

impl MftPart {
    fn add_record(&mut self, number: u64, rec: &mut [u8]) {
        if rec.len() < 512 || &rec[0..4] != b"FILE" || u16_at(rec, 0x16) & 1 == 0 {
            return;
        }
        apply_fixups(rec);
        let base = u64_at(rec, 0x20) & FRN_MASK;
        let extension = base != 0;
        let owner = if extension { base } else { number };
        let mut meta = Meta { in_use: true, sequence: u16_at(rec, 0x10), ..Default::default() };
        let (mut size, mut reparse_tag) = (None, None);
        let mut names = Vec::new();
        let mut spread = extension;
        for a in attributes(rec) {
            match u32_at(a, 0) {
                ATTR_STANDARD_INFORMATION => {
                    if let Some(c) = resident(a).filter(|c| c.len() >= 32) {
                        meta.created = u64_at(c, 0);
                        meta.modified = u64_at(c, 8);
                        meta.accessed = u64_at(c, 24);
                    }
                }
                ATTR_LIST => spread = true,
                ATTR_FILE_NAME => {
                    if let Some(c) = resident(a).filter(|c| c.len() >= 0x42) {
                        let end = 0x42 + c[0x40] as usize * 2;
                        if c[0x41] != NAMESPACE_DOS && end <= c.len() {
                            names.push((u64_at(c, 0) & FRN_MASK, &c[0x42..end]));
                        }
                    }
                }
                ATTR_DATA if a[9] == 0 => {
                    if a[8] == 0 {
                        size = Some(u32_at(a, 0x10) as u64);
                    } else if a.len() >= 0x38 && u64_at(a, 0x10) == 0 {
                        size = Some(u64_at(a, 0x30));
                    }
                }
                ATTR_REPARSE_POINT => {
                    reparse_tag = resident(a).filter(|c| c.len() >= 4).map(|c| u32_at(c, 0));
                }
                _ => {}
            }
        }
        if spread || names.len() > 1 {
            self.links.extend(names.into_iter().map(|(parent, name)| (owner, parent, utf16le(name))));
        }
        if extension {
            if size.is_some() || reparse_tag.is_some() {
                self.late.push(Late { owner, size, reparse_tag });
            }
        } else {
            meta.size = size.unwrap_or(0);
            meta.reparse_tag = reparse_tag.unwrap_or(0);
            if let Some(slot) = self.meta.get_mut((number - self.first) as usize) {
                *slot = meta;
            }
        }
    }
}

// ------------------------------------------------------------------ directory tree

/// Directory records of one volume plus the journal position they belong to.
/// Journal records name only a parent reference, so live updates need this.
#[derive(Debug, Clone)]
pub struct DirTree {
    pub letter: char,
    pub journal: JournalInfo,
    /// record number -> (parent record number, name)
    pub dirs: HashMap<u64, (u64, Box<str>)>,
}

impl DirTree {
    pub fn new(letter: char, journal: JournalInfo) -> Self {
        Self { letter, journal, dirs: HashMap::new() }
    }

    pub fn insert(&mut self, r: &UsnRecord) {
        self.dirs.insert(r.frn & FRN_MASK, (r.parent_frn & FRN_MASK, r.name.as_str().into()));
    }

    /// Full path without trailing separator (`F:` for the root). None for
    /// metafile folders and orphans.
    pub fn path(&self, frn: u64) -> Option<String> {
        let mut cur = frn & FRN_MASK;
        let mut parts: Vec<&str> = Vec::new();
        while cur != ROOT_RECORD {
            if cur < FIRST_USER_RECORD || parts.len() > 1024 {
                return None;
            }
            let (parent, name) = self.dirs.get(&cur)?;
            parts.push(name);
            cur = *parent;
        }
        let mut out = format!("{}:", self.letter);
        for p in parts.iter().rev() {
            out.push('\\');
            out.push_str(p);
        }
        Some(out)
    }

    /// Only the directory tree, for live updates of an index loaded from disk.
    pub fn scan(letter: char) -> Result<Self> {
        let vol = Volume::open(letter)?;
        let mut tree = Self::new(letter, vol.journal()?);
        for r in vol.scan(false)?.0 {
            if r.attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
                tree.insert(&r);
            }
        }
        Ok(tree)
    }
}

pub fn is_metafile(frn: u64) -> bool {
    frn & FRN_MASK < FIRST_USER_RECORD
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn usn_v2(frn: u64, parent: u64, reason: u32, attributes: u32, name: &str) -> Vec<u8> {
        let name: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let len = (60 + name.len()).next_multiple_of(8);
        let mut b = vec![0u8; len];
        b[0..4].copy_from_slice(&(len as u32).to_le_bytes());
        b[4..6].copy_from_slice(&2u16.to_le_bytes());
        b[8..16].copy_from_slice(&frn.to_le_bytes());
        b[16..24].copy_from_slice(&parent.to_le_bytes());
        b[24..32].copy_from_slice(&4096i64.to_le_bytes());
        b[32..40].copy_from_slice(&133_000_000_000_000_000u64.to_le_bytes());
        b[40..44].copy_from_slice(&reason.to_le_bytes());
        b[44..48].copy_from_slice(&0xAAAA_AAAAu32.to_le_bytes()); // SourceInfo
        b[48..52].copy_from_slice(&0xBBBB_BBBBu32.to_le_bytes()); // SecurityId
        b[52..56].copy_from_slice(&attributes.to_le_bytes());
        b[56..58].copy_from_slice(&(name.len() as u16).to_le_bytes());
        b[58..60].copy_from_slice(&60u16.to_le_bytes());
        b[60..60 + name.len()].copy_from_slice(&name);
        b
    }

    #[test]
    fn control_codes_match_spec() {
        assert_eq!(FSCTL_ENUM_USN_DATA, 0x000900B3);
        assert_eq!(FSCTL_READ_USN_JOURNAL, 0x000900BB);
        assert_eq!(FSCTL_QUERY_USN_JOURNAL, 0x000900F4);
        assert_eq!(FSCTL_CREATE_USN_JOURNAL, 0x000900E7);
    }

    #[test]
    fn enum_input_offsets() {
        let b = enum_input_28(0x1122_3344_5566_7788);
        assert_eq!(b.len(), 28);
        assert_eq!(b[0..8], 0x1122_3344_5566_7788u64.to_le_bytes());
        assert_eq!(b[8..16], [0; 8]);
        assert_eq!(b[16..24], [0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x7F]);
        assert_eq!(b[24..26], [2, 0]);
        assert_eq!(b[26..28], [3, 0]);

        let l = enum_input_36(0x1122_3344_5566_7788);
        assert_eq!(l.len(), 36);
        assert_eq!(l[0..24], b[0..24]);
        assert_eq!(l[24..28], [2, 0, 0, 0]);
        assert_eq!(l[28..32], [3, 0, 0, 0]);
        assert_eq!(l[32..36], [0; 4]);
    }

    #[test]
    fn journal_input_offsets() {
        let b = read_journal_input(0x0102_0304_0506_0708, 0xA1A2_A3A4_A5A6_A7A8);
        assert_eq!(b.len(), 44);
        assert_eq!(b[0..8], 0x0102_0304_0506_0708i64.to_le_bytes());
        assert_eq!(b[8..12], [0xFF; 4]);
        assert_eq!(b[12..32], [0; 20]);
        assert_eq!(b[32..40], 0xA1A2_A3A4_A5A6_A7A8u64.to_le_bytes());
        assert_eq!(b[40..42], [2, 0]);
        assert_eq!(b[42..44], [2, 0]);
    }

    #[test]
    fn enum_errors_are_classified_by_code() {
        assert_eq!(classify_enum_error(38, false), EnumStep::Done);
        assert_eq!(classify_enum_error(38, true), EnumStep::Done);
        assert_eq!(classify_enum_error(1784, false), EnumStep::RetryLarge);
        assert_eq!(classify_enum_error(87, false), EnumStep::RetryLarge);
        assert_eq!(classify_enum_error(87, true), EnumStep::Fail);
        assert_eq!(classify_enum_error(5, false), EnumStep::Fail);
    }

    #[test]
    fn decodes_v2_record() {
        let b = usn_v2(0x0007_0000_0000_1234, 0x0005_0000_0000_0005, USN_REASON_FILE_CREATE, 0x20, "read mé.md");
        let r = decode_usn_record_v2(&b).unwrap();
        assert_eq!(r.frn, 0x0007_0000_0000_1234);
        assert_eq!(r.parent_frn, 0x0005_0000_0000_0005);
        assert_eq!(r.usn, 4096);
        assert_eq!(r.timestamp, 133_000_000_000_000_000);
        assert_eq!(r.reason, 0x100);
        assert_eq!(r.attributes, 0x20);
        assert_eq!(r.name, "read mé.md");
    }

    #[test]
    fn rejects_v3_short_and_overlong_names() {
        let good = usn_v2(1, 5, 0, 0x20, "a");
        assert!(decode_usn_record_v2(&good[..59]).is_none());
        let mut v3 = good.clone();
        v3[4] = 3;
        assert!(decode_usn_record_v2(&v3).is_none());
        let mut long = good.clone();
        long[56] = 200;
        assert!(decode_usn_record_v2(&long).is_none());
        let mut odd = good;
        odd[56] = 1;
        assert!(decode_usn_record_v2(&odd).is_none());
    }

    #[test]
    fn buffer_walk_reads_cursor_and_skips_foreign_versions() {
        let mut buf = 0x99u64.to_le_bytes().to_vec();
        buf.extend(usn_v2(20, 5, 0, 0x10, "dir"));
        let mut v3 = usn_v2(21, 5, 0, 0x20, "v3");
        v3[4] = 3;
        buf.extend(v3);
        buf.extend(usn_v2(22, 20, 0, 0x20, "file.txt"));
        let mut names = Vec::new();
        assert_eq!(parse_usn_buffer(&buf, |r| names.push(r.name)), (0x99, 1));
        assert_eq!(names, ["dir", "file.txt"]);
    }

    #[test]
    fn junctions_are_name_surrogate_directories() {
        assert!(is_junction(0x410, 0xA000_0003)); // mount point
        assert!(is_junction(0x410, 0xA000_000C)); // symlink
        assert!(is_junction(0x410, 0)); // unknown tag
        assert!(!is_junction(0x410, 0x9000_001A)); // cloud folder
        assert!(!is_junction(0x10, 0));
        assert!(!is_junction(0x420, 0xA000_000C)); // file symlink
    }

    #[test]
    fn volume_roots_are_recognised() {
        assert_eq!(volume_letter("f:\\"), Some('F'));
        assert_eq!(volume_letter("C:/"), Some('C'));
        assert_eq!(volume_letter("C:"), Some('C'));
        assert_eq!(volume_letter("C:\\Windows"), None);
        assert_eq!(volume_letter("\\\\server\\share"), None);
    }

    #[test]
    fn tree_masks_sequence_numbers() {
        let mut t = DirTree::new('F', JournalInfo { id: 1, next_usn: 0 });
        for b in [
            usn_v2(0x0003_0000_0000_0020, 0x0005_0000_0000_0005, 0, 0x10, "a"),
            usn_v2(0x0009_0000_0000_0021, 0x0003_0000_0000_0020, 0, 0x10, "b"),
            usn_v2(0x0009_0000_0000_0022, 0x0003_0000_0000_0777, 0, 0x10, "orphan"),
            usn_v2(0x0009_0000_0000_0023, 0x000B_0000_0000_000B, 0, 0x10, "$RmMetadata"),
        ] {
            t.insert(&decode_usn_record_v2(&b).unwrap());
        }
        assert_eq!(t.path(0x0005_0000_0000_0005).as_deref(), Some("F:"));
        assert_eq!(t.path(0x0001_0000_0000_0021).as_deref(), Some("F:\\a\\b"));
        assert_eq!(t.path(0x22), None);
        assert_eq!(t.path(0x23), None);
    }

    // ---- $MFT records

    fn attr_resident(kind: u32, content: &[u8]) -> Vec<u8> {
        let len = (24 + content.len()).next_multiple_of(8);
        let mut a = vec![0u8; len];
        a[0..4].copy_from_slice(&kind.to_le_bytes());
        a[4..8].copy_from_slice(&(len as u32).to_le_bytes());
        a[0x10..0x14].copy_from_slice(&(content.len() as u32).to_le_bytes());
        a[0x14..0x16].copy_from_slice(&24u16.to_le_bytes());
        a[24..24 + content.len()].copy_from_slice(content);
        a
    }

    fn attr_nonresident_data(first_vcn: u64, size: u64) -> Vec<u8> {
        let mut a = vec![0u8; 0x48];
        a[0..4].copy_from_slice(&ATTR_DATA.to_le_bytes());
        a[4..8].copy_from_slice(&0x48u32.to_le_bytes());
        a[8] = 1;
        a[0x10..0x18].copy_from_slice(&first_vcn.to_le_bytes());
        a[0x20..0x22].copy_from_slice(&0x40u16.to_le_bytes());
        a[0x30..0x38].copy_from_slice(&size.to_le_bytes());
        a
    }

    fn file_name(parent: u64, namespace: u8, name: &str) -> Vec<u8> {
        let units: Vec<u16> = name.encode_utf16().collect();
        let mut c = vec![0u8; 0x42];
        c[0..8].copy_from_slice(&parent.to_le_bytes());
        c[0x40] = units.len() as u8;
        c[0x41] = namespace;
        c.extend(units.iter().flat_map(|u| u.to_le_bytes()));
        attr_resident(ATTR_FILE_NAME, &c)
    }

    /// 1024-byte record with real update-sequence protection applied.
    fn file_record(sequence: u16, base: u64, attrs: &[Vec<u8>]) -> Vec<u8> {
        let mut r = vec![0u8; 1024];
        r[0..4].copy_from_slice(b"FILE");
        r[4..6].copy_from_slice(&0x30u16.to_le_bytes());
        r[6..8].copy_from_slice(&3u16.to_le_bytes());
        r[0x10..0x12].copy_from_slice(&sequence.to_le_bytes());
        r[0x14..0x16].copy_from_slice(&0x38u16.to_le_bytes());
        r[0x16] = 1;
        r[0x20..0x28].copy_from_slice(&base.to_le_bytes());
        let mut off = 0x38;
        for a in attrs {
            r[off..off + a.len()].copy_from_slice(a);
            off += a.len();
        }
        r[off..off + 4].copy_from_slice(&[0xFF; 4]);
        r[0x30..0x32].copy_from_slice(&[0x5A, 0xA5]);
        for (i, end) in [510, 1022].into_iter().enumerate() {
            let real = [r[end], r[end + 1]];
            r[0x32 + i * 2..0x34 + i * 2].copy_from_slice(&real);
            r[end..end + 2].copy_from_slice(&[0x5A, 0xA5]);
        }
        r
    }

    fn parse(first: u64, records: Vec<Vec<u8>>) -> MftData {
        let meta = vec![Meta::default(); records.len()];
        let mut part = MftPart { first, meta, ..Default::default() };
        for (i, mut r) in records.into_iter().enumerate() {
            part.add_record(first + i as u64, &mut r);
        }
        let mut d = MftData { meta: vec![Meta::default(); first as usize], links: part.links };
        d.meta.extend(part.meta);
        d.apply_late(&part.late);
        d
    }

    #[test]
    fn file_record_reply_offsets() {
        let mut out = 0x0009_0000_0000_0028u64.to_le_bytes().to_vec();
        out.extend(4u32.to_le_bytes());
        out.extend(*b"FILE");
        let (number, rec) = split_file_record(&mut out).unwrap();
        assert_eq!((number, &rec[..]), (0x28, &b"FILE"[..]));
        out[8] = 5;
        assert!(split_file_record(&mut out).is_none(), "length beyond the reply");
    }

    #[test]
    fn mft_record_yields_size_times_tag_and_links() {
        let mut si = vec![0u8; 48];
        si[0..8].copy_from_slice(&111u64.to_le_bytes());
        si[8..16].copy_from_slice(&222u64.to_le_bytes());
        si[16..24].copy_from_slice(&333u64.to_le_bytes()); // MFT-changed: ignored
        si[24..32].copy_from_slice(&444u64.to_le_bytes());
        let rec = file_record(
            7,
            0,
            &[
                attr_resident(ATTR_STANDARD_INFORMATION, &si),
                file_name(0x0005_0000_0000_0005, 1, "one.txt"),
                file_name(0x0005_0000_0000_0005, NAMESPACE_DOS, "ONE~1.TXT"),
                file_name(0x0003_0000_0000_0020, 0, "two.txt"),
                attr_nonresident_data(0, 5_000_000_000),
                attr_resident(ATTR_REPARSE_POINT, &0x9000_001Au32.to_le_bytes()),
            ],
        );
        let d = parse(40, vec![rec]);
        let m = d.get(0x0007_0000_0000_0028).unwrap();
        assert_eq!((m.size, m.created, m.modified, m.accessed), (5_000_000_000, 111, 222, 444));
        assert_eq!(m.reparse_tag, 0x9000_001A);
        assert_eq!(d.links, [(40, 5, "one.txt".to_string()), (40, 0x20, "two.txt".to_string())]);
        assert!(d.get(0x0008_0000_0000_0028).is_none(), "stale sequence");
    }

    #[test]
    fn extension_record_feeds_its_base() {
        let later = file_record(1, 0x0007_0000_0000_0028, &[attr_nonresident_data(9, 0)]);
        let ext = file_record(1, 0x0007_0000_0000_0028, &[attr_nonresident_data(0, 77)]);
        let d = parse(40, vec![file_record(7, 0, &[]), ext, later]);
        assert_eq!(d.get(0x0007_0000_0000_0028).unwrap().size, 77);
        assert!(!d.meta[41].in_use);
    }

    #[test]
    fn fixups_are_undone_once() {
        let mut data = vec![0u8; 900];
        data[510 - 0x38 - 24] = 0x77; // lands on the first protected word
        let mut rec = file_record(7, 0, &[attr_resident(ATTR_DATA, &data)]);
        assert_eq!(rec[510..512], [0x5A, 0xA5]);
        apply_fixups(&mut rec);
        assert_eq!(rec[510..512], [0x77, 0]);
        let clean = rec.clone();
        apply_fixups(&mut rec);
        assert_eq!(rec, clean, "already clean records stay untouched");
    }

    #[test]
    fn free_and_foreign_records_are_ignored() {
        let mut free = file_record(7, 0, &[]);
        free[0x16] = 0;
        let d = parse(40, vec![free, vec![0u8; 1024]]);
        assert!(!d.meta[40].in_use && !d.meta[41].in_use);
    }
}
