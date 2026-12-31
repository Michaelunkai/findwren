//! Commands, menus and the keyboard map (the defaults of Everything 1.4).

use crate::shell::wide;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_MENU, VK_SHIFT};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::PCWSTR;

macro_rules! commands {
    ($($name:ident)*) => { commands!(@ 100u32; $($name)*); };
    (@ $n:expr; $name:ident $($rest:ident)*) => { pub const $name: u32 = $n; commands!(@ $n + 1; $($rest)*); };
    (@ $n:expr;) => {};
}

commands! {
    NEW_WINDOW CLOSE EXPORT EXIT
    OPEN OPEN_PATH PROPERTIES RENAME DELETE DELETE_PERMANENTLY COPY_FULL_PATH COPY_NAME
    CUT COPY SELECT_ALL INVERT_SELECTION
    STATUS_BAR SIZE_SMALL SIZE_MEDIUM SIZE_LARGE ZOOM_IN ZOOM_OUT ZOOM_RESET SORT_ASCENDING SORT_DESCENDING
    REFRESH FULLSCREEN ON_TOP HOME
    MATCH_CASE MATCH_WHOLE_WORD MATCH_PATH ENABLE_REGEX
    ADD_BOOKMARK REMOVE_BOOKMARK OPTIONS REBUILD HELP ABOUT
    FOCUS_SEARCH FIT_COLUMNS DELETE_WORD FOCUS_LIST CONTEXT_MENU
}
/// Ranges: sort key n, column n on/off, filter n, bookmark n.
pub const SORT_FIRST: u32 = 200;
pub const COLUMN_FIRST: u32 = 220;
pub const FILTER_FIRST: u32 = 240;
pub const BOOKMARK_FIRST: u32 = 300;

/// Name and the search text the filter adds.
pub const FILTERS: [(&str, &str); 8] = [
    ("Everything", ""),
    ("Audio", "audio:"),
    ("Compressed", "zip:"),
    ("Document", "doc:"),
    ("Executable", "exe:"),
    ("Folder", "folder:"),
    ("Picture", "image:"),
    ("Video", "video:"),
];

const CTRL: u32 = 0x100;
const ALT: u32 = 0x200;
const SHIFT: u32 = 0x400;
const EDIT: u32 = 0x1000;
const LIST: u32 = 0x2000;

const KEYS: &[(u32, u32)] = &[
    (CTRL | b'N' as u32, NEW_WINDOW),
    (CTRL | b'W' as u32, CLOSE),
    (0x1B, CLOSE),
    (CTRL | b'S' as u32, EXPORT),
    (CTRL | b'Q' as u32, EXIT),
    (LIST | 0x0D, OPEN),
    (LIST | CTRL | 0x0D, OPEN_PATH),
    (LIST | ALT | 0x0D, PROPERTIES),
    (LIST | 0x71, RENAME),
    (LIST | 0x2E, DELETE),
    (LIST | SHIFT | 0x2E, DELETE_PERMANENTLY),
    (LIST | CTRL | SHIFT | b'C' as u32, COPY_FULL_PATH),
    (LIST | CTRL | b'X' as u32, CUT),
    (LIST | CTRL | b'C' as u32, COPY),
    (LIST | CTRL | 0x2D, COPY),
    (LIST | CTRL | b'A' as u32, SELECT_ALL),
    (LIST | CTRL | 0x6B, FIT_COLUMNS),
    (LIST | SHIFT | 0x79, CONTEXT_MENU),
    (ALT | b'1' as u32, SIZE_SMALL),
    (ALT | b'2' as u32, SIZE_MEDIUM),
    (ALT | b'3' as u32, SIZE_LARGE),
    (CTRL | 0xBB, ZOOM_IN),
    (CTRL | 0xBD, ZOOM_OUT),
    (CTRL | b'0' as u32, ZOOM_RESET),
    (CTRL | 0x60, ZOOM_RESET),
    (ALT | 0x24, HOME),
    (CTRL | b'1' as u32, SORT_FIRST),
    (CTRL | b'2' as u32, SORT_FIRST + 1),
    (CTRL | b'3' as u32, SORT_FIRST + 2),
    (CTRL | b'4' as u32, SORT_FIRST + 3),
    (CTRL | b'6' as u32, SORT_FIRST + 4),
    (CTRL | b'7' as u32, SORT_FIRST + 5),
    (CTRL | b'8' as u32, SORT_FIRST + 6),
    (0x74, REFRESH),
    (0x7A, FULLSCREEN),
    (CTRL | b'T' as u32, ON_TOP),
    (CTRL | b'I' as u32, MATCH_CASE),
    (CTRL | b'B' as u32, MATCH_WHOLE_WORD),
    (CTRL | b'U' as u32, MATCH_PATH),
    (CTRL | b'R' as u32, ENABLE_REGEX),
    (CTRL | b'D' as u32, ADD_BOOKMARK),
    (CTRL | b'P' as u32, OPTIONS),
    (0x70, HELP),
    (CTRL | 0x70, ABOUT),
    (CTRL | b'F' as u32, FOCUS_SEARCH),
    (0x72, FOCUS_SEARCH),
    (ALT | b'D' as u32, FOCUS_SEARCH),
    (EDIT | CTRL | 0x08, DELETE_WORD),
    (EDIT | 0x0D, FOCUS_LIST),
];

/// Command for a key with the current modifiers. `list` tells where the focus is.
pub fn command_for(vk: u32, list: bool) -> Option<u32> {
    let down = |k: i32| unsafe { GetKeyState(k) } < 0;
    let mut code = vk;
    for (k, bit) in [(VK_CONTROL, CTRL), (VK_MENU, ALT), (VK_SHIFT, SHIFT)] {
        if down(k.0 as i32) {
            code |= bit;
        }
    }
    lookup(code, list)
}

fn lookup(code: u32, list: bool) -> Option<u32> {
    let scope = if list { LIST } else { EDIT };
    KEYS.iter().find(|(k, _)| *k == code || *k == code | scope).map(|(_, c)| *c)
}

type Item<'a> = (u32, &'a str);

pub fn append(menu: HMENU, id: u32, text: &str) {
    let t = wide(text);
    let flags = if text.is_empty() { MF_SEPARATOR } else { MF_STRING };
    unsafe {
        let _ = AppendMenuW(menu, flags, id as usize, PCWSTR(t.as_ptr()));
    }
}

fn append_menu(menu: HMENU, text: &str, items: &[Item]) -> windows::core::Result<HMENU> {
    unsafe {
        let sub = CreatePopupMenu()?;
        items.iter().for_each(|(id, t)| append(sub, *id, t));
        let t = wide(text);
        AppendMenuW(menu, MF_POPUP, sub.0 as usize, PCWSTR(t.as_ptr()))?;
        Ok(sub)
    }
}

pub fn menu_bar(bookmarks: &[(String, String)]) -> windows::core::Result<HMENU> {
    let bar = unsafe { CreateMenu()? };
    append_menu(bar, "&File", &[
        (NEW_WINDOW, "&New Search Window\tCtrl+N"),
        (0, ""),
        (EXPORT, "&Export...\tCtrl+S"),
        (0, ""),
        (OPEN, "&Open\tEnter"),
        (OPEN_PATH, "Open &Path\tCtrl+Enter"),
        (COPY_FULL_PATH, "Copy &Full Name to Clipboard\tCtrl+Shift+C"),
        (RENAME, "&Rename\tF2"),
        (DELETE, "&Delete\tDel"),
        (PROPERTIES, "P&roperties\tAlt+Enter"),
        (0, ""),
        (CLOSE, "&Close\tCtrl+W"),
        (EXIT, "E&xit\tCtrl+Q"),
    ])?;
    append_menu(bar, "&Edit", &[
        (CUT, "Cu&t\tCtrl+X"),
        (COPY, "&Copy\tCtrl+C"),
        (COPY_NAME, "Copy &Name to Clipboard"),
        (0, ""),
        (SELECT_ALL, "Select &All\tCtrl+A"),
        (INVERT_SELECTION, "&Invert Selection"),
    ])?;
    let view = append_menu(bar, "&View", &[(STATUS_BAR, "Status &Bar"), (0, "")])?;
    append_menu(view, "&Window Size", &[
        (SIZE_SMALL, "&Small\tAlt+1"),
        (SIZE_MEDIUM, "&Medium\tAlt+2"),
        (SIZE_LARGE, "&Large\tAlt+3"),
    ])?;
    append_menu(view, "&Zoom", &[
        (ZOOM_IN, "Zoom &In\tCtrl++"),
        (ZOOM_OUT, "Zoom &Out\tCtrl+-"),
        (ZOOM_RESET, "&Reset\tCtrl+0"),
    ])?;
    append_menu(view, "S&ort by", &[
        (SORT_FIRST, "&Name\tCtrl+1"),
        (SORT_FIRST + 1, "&Path\tCtrl+2"),
        (SORT_FIRST + 2, "&Size\tCtrl+3"),
        (SORT_FIRST + 3, "&Extension\tCtrl+4"),
        (SORT_FIRST + 4, "Date &Modified\tCtrl+6"),
        (SORT_FIRST + 5, "Date &Created\tCtrl+7"),
        (SORT_FIRST + 6, "&Attributes\tCtrl+8"),
        (SORT_FIRST + 7, "Date A&ccessed"),
        (0, ""),
        (SORT_ASCENDING, "Ascen&ding"),
        (SORT_DESCENDING, "Descendin&g"),
    ])?;
    for (id, t) in [
        (HOME, "&Home\tAlt+Home"),
        (REFRESH, "&Refresh\tF5"),
        (0, ""),
        (FULLSCREEN, "&Fullscreen\tF11"),
        (ON_TOP, "On &Top\tCtrl+T"),
    ] {
        append(view, id, t);
    }
    let search = append_menu(bar, "&Search", &[
        (MATCH_CASE, "Match &Case\tCtrl+I"),
        (MATCH_WHOLE_WORD, "Match Whole &Word\tCtrl+B"),
        (MATCH_PATH, "Match &Path\tCtrl+U"),
        (ENABLE_REGEX, "Enable &Regex\tCtrl+R"),
        (0, ""),
    ])?;
    for (i, (name, _)) in FILTERS.iter().enumerate() {
        append(search, FILTER_FIRST + i as u32, name);
    }
    let marks = append_menu(bar, "&Bookmarks", &[
        (ADD_BOOKMARK, "&Add to Bookmarks\tCtrl+D"),
        (REMOVE_BOOKMARK, "&Remove Current Search"),
        (0, ""),
    ])?;
    for (i, (name, _)) in bookmarks.iter().take(200).enumerate() {
        append(marks, BOOKMARK_FIRST + i as u32, &name.replace('&', "&&"));
    }
    append_menu(bar, "&Tools", &[(REBUILD, "Re&build Index"), (0, ""), (OPTIONS, "&Options...\tCtrl+P")])?;
    append_menu(bar, "&Help", &[(HELP, "&Search Syntax\tF1"), (0, ""), (ABOUT, "&About Findwren\tCtrl+F1")])?;
    Ok(bar)
}

pub fn check(menu: HMENU, id: u32, on: bool) {
    let state = MF_BYCOMMAND | if on { MF_CHECKED } else { MF_UNCHECKED };
    unsafe { CheckMenuItem(menu, id, state.0) };
}

pub const HELP_TEXT: &str = "\
abc 123\tboth words
abc | 123\teither word
!abc\twithout abc
\"a b\"\texact text
*  ?\tany text, any one character
C:\\Windows\\\tinside a folder
*.pdf   ext:pdf;doc\tby extension
size:>1gb   size:10mb..20mb\tby size
dm:today   dm:thisweek   dm:>2026-01-01\tby date modified
file:   folder:\tonly files, only folders
audio: doc: exe: image: video: zip:\tby type
regex:^a.*z$\tregular expression
case:   path:   wholewords:\tmatch options for one word
dupe:\tsame name and size";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcuts_depend_on_focus() {
        assert_eq!(lookup(0x0D, true), Some(OPEN));
        assert_eq!(lookup(0x0D, false), Some(FOCUS_LIST));
        assert_eq!(lookup(0x2E, false), None, "Delete in the search box edits text");
        assert_eq!(lookup(CTRL | b'C' as u32, false), None);
        assert_eq!(lookup(CTRL | b'I' as u32, false), Some(MATCH_CASE));
        assert_eq!(lookup(0x1B, true), Some(CLOSE));
    }

    #[test]
    fn command_ids_do_not_overlap() {
        assert!(CONTEXT_MENU < SORT_FIRST);
        assert!(FILTER_FIRST + (FILTERS.len() as u32) < BOOKMARK_FIRST);
        let mut keys: Vec<_> = KEYS.iter().map(|k| k.0).collect();
        keys.sort();
        assert!(keys.windows(2).all(|w| w[0] != w[1]), "one command per key");
    }
}
