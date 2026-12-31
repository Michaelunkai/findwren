//! Text shown in the result list and status bar, and what to highlight.

use crate::api::group_digits;
use crate::index::{FILETIME_TO_UNIX_EPOCH, FileEntry, SortKey};
use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows::Win32::Globalization::{DATE_SHORTDATE, GetDateFormatEx, GetTimeFormatEx, TIME_NOSECONDS};
use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
use windows::core::PCWSTR;

pub fn column_title(key: SortKey) -> &'static str {
    match key {
        SortKey::Name => "Name",
        SortKey::Parent | SortKey::FullPath => "Path",
        SortKey::Size => "Size",
        SortKey::Extension => "Extension",
        SortKey::Created => "Date Created",
        SortKey::Modified => "Date Modified",
        SortKey::Accessed => "Date Accessed",
        SortKey::Attributes => "Attributes",
    }
}

pub fn cell(f: &FileEntry, key: SortKey) -> String {
    match key {
        SortKey::Name => f.name().into(),
        SortKey::Parent | SortKey::FullPath => folder(f),
        SortKey::Size if f.is_file => size_kb(f.size),
        SortKey::Size => String::new(),
        SortKey::Extension => f.extension().to_lowercase(),
        SortKey::Created => local_time(f.created),
        SortKey::Modified => local_time(f.modified),
        SortKey::Accessed => local_time(f.accessed),
        SortKey::Attributes => attributes(f.attributes),
    }
}

/// Containing folder; a volume root keeps its backslash.
pub fn folder(f: &FileEntry) -> String {
    if f.parent().ends_with(':') { format!("{}\\", f.parent()) } else { f.parent().into() }
}

/// Whole kilobytes, rounded up like Explorer does.
pub fn size_kb(bytes: u64) -> String {
    format!("{} KB", group_digits(bytes.div_ceil(1024)))
}

/// Date and time in the user's time zone and format.
pub fn local_time(unix: u64) -> String {
    if unix == 0 {
        return String::new();
    }
    let ticks = unix * 10_000_000 + FILETIME_TO_UNIX_EPOCH;
    let ft = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    let (mut utc, mut local) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    let (mut d, mut t) = ([0u16; 80], [0u16; 80]);
    unsafe {
        if FileTimeToSystemTime(&ft, &mut utc).is_err() || SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).is_err() {
            return String::new();
        }
        GetDateFormatEx(PCWSTR::null(), DATE_SHORTDATE, Some(&local), PCWSTR::null(), Some(&mut d), PCWSTR::null());
        GetTimeFormatEx(PCWSTR::null(), TIME_NOSECONDS, Some(&local), PCWSTR::null(), Some(&mut t));
    }
    let s = |b: &[u16]| String::from_utf16_lossy(b.split(|&c| c == 0).next().unwrap_or(&[]));
    format!("{} {}", s(&d), s(&t))
}

fn attributes(a: u32) -> String {
    const LETTERS: [(u32, char); 12] = [
        (0x1, 'R'), (0x2, 'H'), (0x4, 'S'), (0x10, 'D'), (0x20, 'A'), (0x100, 'T'), (0x200, 'P'),
        (0x400, 'L'), (0x800, 'C'), (0x1000, 'O'), (0x2000, 'I'), (0x4000, 'E'),
    ];
    LETTERS.iter().filter(|(bit, _)| a & bit != 0).map(|(_, c)| c).collect()
}

/// Plain words of a search that can appear in a name or path.
pub fn highlight_terms(search: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut quoted = false;
    let mut term = String::new();
    for c in search.chars().chain([' ']) {
        match c {
            '"' => quoted = !quoted,
            ' ' | '|' if !quoted => {
                let t = std::mem::take(&mut term);
                let t = t.trim_matches(['<', '>']);
                // Exclusions and `size:`-like functions are not visible text.
                if t.starts_with('!') || t.find(':').is_some_and(|i| i > 1) {
                    continue;
                }
                out.extend(t.split(['*', '?']).filter(|p| !p.is_empty()).map(str::to_lowercase));
            }
            _ => term.push(c),
        }
    }
    out
}

/// Split `text` into runs, true where a term matches.
pub fn runs(text: &str, terms: &[String]) -> Vec<(String, bool)> {
    let chars: Vec<char> = text.chars().collect();
    let lower: Vec<char> = chars.iter().map(|c| c.to_lowercase().next().unwrap_or(*c)).collect();
    let mut on = vec![false; chars.len()];
    for t in terms {
        let t: Vec<char> = t.chars().collect();
        for i in 0..(lower.len() + 1).saturating_sub(t.len()) {
            if lower[i..i + t.len()] == t[..] {
                on[i..i + t.len()].fill(true);
            }
        }
    }
    let mut out: Vec<(String, bool)> = Vec::new();
    for (c, b) in chars.into_iter().zip(on) {
        match out.last_mut() {
            Some((s, last)) if *last == b => s.push(c),
            _ => out.push((c.into(), b)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cells() {
        let mut f = FileEntry::new("C:\\pagefile.SYS", true, 1);
        f.size = 1_048_577;
        f.attributes = 0x26;
        assert_eq!(cell(&f, SortKey::Name), "pagefile.SYS");
        assert_eq!(cell(&f, SortKey::Parent), "C:\\");
        assert_eq!(cell(&f, SortKey::Size), "1,025 KB");
        assert_eq!(cell(&f, SortKey::Attributes), "HSA");
        assert_eq!(size_kb(0), "0 KB");
        assert_eq!(cell(&FileEntry::new("C:\\d", false, 1), SortKey::Size), "");
        assert_eq!(local_time(0), "");
        assert!(local_time(1_767_225_600).contains("20"));
    }

    #[test]
    fn highlighting() {
        assert_eq!(highlight_terms("foo *.RS !bar size:>1mb \"a b\""), ["foo", ".rs", "a b"]);
        assert_eq!(runs("Foofoo.rs", &["foo".into()]), [("Foofoo".into(), true), (".rs".into(), false)]);
        assert_eq!(runs("ab", &["abc".into()]), [("ab".into(), false)]);
    }
}
