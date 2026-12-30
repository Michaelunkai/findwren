//! Native Win32 GUI mirroring Everything's main window:
//! menu bar, search edit, SysListView32 results, status bar, context menu.

use crate::index::FileIndex;
use crate::query::{SearchContext, search};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{COLOR_WINDOW, GetSysColorBrush, SYS_COLOR_INDEX, UpdateWindow};
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::UI::Controls::*;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;

static GLOBAL_INDEX: OnceLock<Arc<FileIndex>> = OnceLock::new();

pub fn set_global_index(idx: Arc<FileIndex>) {
    let _ = GLOBAL_INDEX.set(idx);
}

/// The main window, for requests arriving from other threads. 0 = none.
static MAIN_WINDOW: AtomicIsize = AtomicIsize::new(0);
/// Bring the window up; lparam is an optional boxed search text.
const WM_SHOW_REQUEST: u32 = WM_APP + 1;

/// Bring the window to the front, optionally with a new search. False when
/// this process has no window.
pub fn show(search: Option<&str>) -> bool {
    let hwnd = MAIN_WINDOW.load(Ordering::Acquire);
    if hwnd == 0 {
        return false;
    }
    let text = search.map_or(std::ptr::null_mut(), |s| Box::into_raw(Box::new(wide(s))));
    let hwnd = HWND(hwnd as *mut core::ffi::c_void);
    unsafe {
        let sent = PostMessageW(Some(hwnd), WM_SHOW_REQUEST, WPARAM(0), LPARAM(text as isize)).is_ok();
        if !sent && !text.is_null() {
            drop(Box::from_raw(text));
        }
        sent
    }
}

const IDC_SEARCH: i32 = 1001;
const IDC_LIST: i32 = 1002;
const IDC_STATUS: i32 = 1003;
const ID_FILE_EXIT: i32 = 2001;
const ID_SEARCH_REFRESH: i32 = 2002;
const ID_EDIT_COPY: i32 = 2003;
const ID_EDIT_COPY_FULL: i32 = 2004;
const ID_TOOLS_OPTIONS: i32 = 2005;
const ID_HELP_ABOUT: i32 = 2006;

const COL_NAME: i32 = 0;
const COL_PATH: i32 = 1;
const COL_SIZE: i32 = 2;
const COL_EXT: i32 = 3;
const COL_CREATED: i32 = 4;
const COL_MODIFIED: i32 = 5;
const COL_ACCESSED: i32 = 6;
const COL_ATTRS: i32 = 7;

pub struct GuiApp {
    results: Mutex<Vec<usize>>,
    /// Outer window size, updated while not minimised or maximised.
    size: Mutex<(i32, i32)>,
}

impl GuiApp {
    /// Run until the window closes; returns its last normal size.
    pub fn run(index: Arc<FileIndex>, size: (i32, i32), search: Option<&str>) -> anyhow::Result<(i32, i32)> {
        set_global_index(index);

        unsafe {
            let icc = INITCOMMONCONTROLSEX {
                dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
                dwICC: INITCOMMONCONTROLSEX_ICC(1 | 4), // ICC_LISTVIEW_CLASSES | ICC_BAR_CLASSES
            };
            InitCommonControlsEx(&icc);

            let hinst = windows::Win32::Foundation::HINSTANCE(GetModuleHandleW(None)?.0);
            let class_name = w!("EverythingRsMain");
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(window_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinst.into(),
                hIcon: LoadIconW(None, IDI_APPLICATION)?,
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                hbrBackground: GetSysColorBrush(SYS_COLOR_INDEX(COLOR_WINDOW.0 + 1)),
                lpszMenuName: windows::core::PCWSTR::null(),
                lpszClassName: class_name,
                hIconSm: LoadIconW(None, IDI_APPLICATION)?,
            };
            RegisterClassExW(&wc);

            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class_name,
                w!("Everything"),
                WS_OVERLAPPEDWINDOW,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                size.0,
                size.1,
                None,
                None,
                Some(hinst),
                None,
            )?;

            let app = Box::new(GuiApp {
                results: Mutex::new(Vec::new()),
                size: Mutex::new(size),
            });
            let app = Box::into_raw(app);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, app as isize);

            // Menu bar: File / Edit / Search / Tools / Help
            let menu = build_menu()?;
            SetMenu(hwnd, Some(menu))?;

            // Search edit
            let _search_edit = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("EDIT"),
                w!(""),
                WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | ES_AUTOHSCROLL as u32),
                4,
                4,
                600,
                24,
                Some(hwnd),
                Some(HMENU(IDC_SEARCH as *mut core::ffi::c_void)),
                Some(hinst),
                None,
            )?;

            // Results list view
            let list = CreateWindowExW(
                WS_EX_CLIENTEDGE,
                WC_LISTVIEW,
                w!(""),
                WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | LVS_REPORT | LVS_SHOWSELALWAYS),
                4,
                32,
                880,
                400,
                Some(hwnd),
                Some(HMENU(IDC_LIST as *mut core::ffi::c_void)),
                Some(hinst),
                None,
            )?;
            setup_columns(list)?;
            let ext = LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER;
            SendMessageW(
                list,
                LVM_SETEXTENDEDLISTVIEWSTYLE,
                Some(WPARAM(ext as usize)),
                Some(LPARAM(ext as isize)),
            );

            // Status bar
            let _status = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("msctls_statusbar32"),
                w!(""),
                WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0),
                0,
                0,
                0,
                0,
                Some(hwnd),
                Some(HMENU(IDC_STATUS as *mut core::ffi::c_void)),
                Some(hinst),
                None,
            )?;

            ShowWindow(hwnd, SW_SHOW);
            UpdateWindow(hwnd);
            MAIN_WINDOW.store(hwnd.0 as isize, Ordering::Release);
            if search.is_some() {
                show(search);
            }

            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let size = *(*app).size.lock().unwrap();
            Ok(size)
        }
    }
}

fn build_menu() -> Result<HMENU, windows::core::Error> {
    unsafe {
        let menu = CreateMenu()?;
        let file = CreatePopupMenu()?;
        AppendMenuW(file, MF_STRING, ID_FILE_EXIT as usize, w!("E&xit\tAlt+F4"))?;
        AppendMenuW(menu, MF_POPUP, file.0 as usize, w!("&File"))?;

        let edit = CreatePopupMenu()?;
        AppendMenuW(edit, MF_STRING, ID_EDIT_COPY as usize, w!("&Copy\tCtrl+C"))?;
        AppendMenuW(
            edit,
            MF_STRING,
            ID_EDIT_COPY_FULL as usize,
            w!("Copy &Full Path And Name\tCtrl+Shift+C"),
        )?;
        AppendMenuW(menu, MF_POPUP, edit.0 as usize, w!("&Edit"))?;

        let search_menu = CreatePopupMenu()?;
        AppendMenuW(search_menu, MF_STRING, ID_SEARCH_REFRESH as usize, w!("&Refresh\tF5"))?;
        AppendMenuW(menu, MF_POPUP, search_menu.0 as usize, w!("&Search"))?;

        let tools = CreatePopupMenu()?;
        AppendMenuW(tools, MF_STRING, ID_TOOLS_OPTIONS as usize, w!("&Options...\tCtrl+P"))?;
        AppendMenuW(menu, MF_POPUP, tools.0 as usize, w!("&Tools"))?;

        let help = CreatePopupMenu()?;
        AppendMenuW(help, MF_STRING, ID_HELP_ABOUT as usize, w!("&About Everything"))?;
        AppendMenuW(menu, MF_POPUP, help.0 as usize, w!("&Help"))?;

        Ok(menu)
    }
}

fn setup_columns(list: HWND) -> Result<(), windows::core::Error> {
    unsafe {
        let cols: [(&str, i32); 8] = [
            ("Name", 200),
            ("Path", 300),
            ("Size", 80),
            ("Extension", 70),
            ("Date Created", 120),
            ("Date Modified", 120),
            ("Date Accessed", 120),
            ("Attributes", 120),
        ];
        for (i, (title, width)) in cols.iter().enumerate() {
            let mut text: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
            let col = LVCOLUMNW {
                mask: LVCF_FMT | LVCF_WIDTH | LVCF_TEXT,
                fmt: LVCFMT_LEFT,
                cx: *width,
                pszText: windows::core::PWSTR(text.as_mut_ptr()),
                ..Default::default()
            };
            SendMessageW(
                list,
                LVM_INSERTCOLUMNW,
                Some(WPARAM(i)),
                Some(LPARAM(std::ptr::addr_of!(col) as isize)),
            );
        }
    }
    Ok(())
}

#[allow(unsafe_op_in_unsafe_fn)]
unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let id = (wp.0 & 0xFFFF) as i32;
            let code = ((wp.0 >> 16) & 0xFFFF) as i32;
            match id {
                ID_FILE_EXIT => {
                    let _ = DestroyWindow(hwnd);
                    return LRESULT(0);
                }
                ID_SEARCH_REFRESH => {
                    do_search(hwnd);
                    return LRESULT(0);
                }
                ID_EDIT_COPY => {
                    copy_selection(hwnd, false);
                    return LRESULT(0);
                }
                ID_EDIT_COPY_FULL => {
                    copy_selection(hwnd, true);
                    return LRESULT(0);
                }
                ID_HELP_ABOUT => {
                    let _ = MessageBoxW(
                        Some(hwnd),
                        w!("Everything (Rust reverse-engineering clone)\nIndex + search engine in Rust."),
                        w!("About"),
                        MB_OK | MB_ICONINFORMATION,
                    );
                    return LRESULT(0);
                }
                _ => {}
            }
            if code as u32 == EN_CHANGE {
                do_search(hwnd);
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_KEYDOWN => {
            let vk = wp.0 & 0xFFFF;
            if vk == 0x74 {
                // VK_F5
                do_search(hwnd);
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_NOTIFY => {
            let nmhdr = &*(lp.0 as *const NMLVDISPINFOW);
            if nmhdr.hdr.code == LVN_ITEMACTIVATE {
                open_selected(hwnd);
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_CONTEXTMENU => {
            let Ok(menu) = CreatePopupMenu() else { return LRESULT(0) };
            let _ = AppendMenuW(menu, MF_STRING, ID_EDIT_COPY as usize, w!("&Copy"));
            let _ = AppendMenuW(
                menu,
                MF_STRING,
                ID_EDIT_COPY_FULL as usize,
                w!("Copy &Full Path And Name"),
            );
            let pt = POINT {
                x: (lp.0 & 0xFFFF) as i32,
                y: ((lp.0 >> 16) & 0xFFFF) as i32,
            };
            TrackPopupMenu(
                menu,
                TPM_LEFTBUTTON | TPM_RIGHTBUTTON,
                pt.x,
                pt.y,
                None,
                hwnd,
                None,
            );
            return LRESULT(0);
        }
        WM_SHOW_REQUEST => {
            if lp.0 != 0 {
                let text = Box::from_raw(lp.0 as *mut Vec<u16>);
                if let Ok(edit) = GetDlgItem(Some(hwnd), IDC_SEARCH) {
                    // Sends EN_CHANGE, which runs the search.
                    let _ = SetWindowTextW(edit, windows::core::PCWSTR(text.as_ptr()));
                }
            }
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
            let _ = SetForegroundWindow(hwnd);
            LRESULT(0)
        }
        WM_SIZE => {
            let app = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const GuiApp;
            let mut r = windows::Win32::Foundation::RECT::default();
            if wp.0 as u32 == SIZE_RESTORED && !app.is_null() && GetWindowRect(hwnd, &mut r).is_ok() {
                *(*app).size.lock().unwrap() = (r.right - r.left, r.bottom - r.top);
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_DESTROY => {
            MAIN_WINDOW.store(0, Ordering::Release);
            PostQuitMessage(0);
            return LRESULT(0);
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

fn do_search(hwnd: HWND) {
    unsafe {
        let edit = GetDlgItem(Some(hwnd), IDC_SEARCH).unwrap();
        let mut buf = [0u16; 1024];
        let len = SendMessageW(
            edit,
            WM_GETTEXT,
            Some(WPARAM(1024)),
            Some(LPARAM(buf.as_mut_ptr() as isize)),
        );
        let query = String::from_utf16_lossy(&buf[..len.0 as usize]);

        let Some(idx) = GLOBAL_INDEX.get() else { return };
        let files = idx.entries();
        let ctx = SearchContext::default();
        let results = search(&query, &files, &ctx, 1_000_000).unwrap_or_default();

        let list = GetDlgItem(Some(hwnd), IDC_LIST).unwrap();
        let count = results.len();
        SendMessageW(
            list,
            LVM_SETITEMCOUNT,
            Some(WPARAM(count)),
            Some(LPARAM(0)),
        );

        // Keep every cell buffer alive until after the LVM_SETITEMW calls.
        let mut texts: Vec<Vec<u16>> = Vec::with_capacity(count * 8);
        for &i in &results {
            let f = &files[i];
            texts.push(wide(&f.name));
            texts.push(wide(&f.path));
            texts.push(wide(&f.size_display()));
            texts.push(wide(&f.extension));
            texts.push(wide(&format_unix(f.created)));
            texts.push(wide(&format_unix(f.modified)));
            texts.push(wide(&format_unix(f.accessed)));
            texts.push(wide(&format_attrs(f.attributes)));
        }

        for (row, t) in texts.chunks(8).enumerate() {
            for (col, text) in t.iter().enumerate() {
                let item = LVITEMW {
                    mask: LVIF_TEXT,
                    iItem: row as i32,
                    iSubItem: col as i32,
                    pszText: windows::core::PWSTR(text.as_ptr() as *mut u16),
                    ..Default::default()
                };
                SendMessageW(
                    list,
                    LVM_SETITEMW,
                    Some(WPARAM(row)),
                    Some(LPARAM(std::ptr::addr_of!(item) as isize)),
                );
            }
        }

        let status = GetDlgItem(Some(hwnd), IDC_STATUS).unwrap();
        let status_text = wide(&format!("{} results found", count));
        SendMessageW(
            status,
            SB_SETTEXTW,
            Some(WPARAM(0)),
            Some(LPARAM(status_text.as_ptr() as isize)),
        );

        let app_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
        if app_ptr != 0 {
            let app = &*(app_ptr as *const GuiApp);
            if let Ok(mut r) = app.results.lock() {
                *r = results;
            }
        }
    }
}

fn copy_selection(hwnd: HWND, full_path: bool) {
    unsafe {
        let list = GetDlgItem(Some(hwnd), IDC_LIST).unwrap();
        let count =
            SendMessageW(list, LVM_GETITEMCOUNT, Some(WPARAM(0)), Some(LPARAM(0))).0 as usize;
        let mut out = String::new();
        let Some(idx) = GLOBAL_INDEX.get() else { return };
        let files = idx.entries();
        for row in 0..count {
            let sel = SendMessageW(
                list,
                LVM_GETITEMSTATE,
                Some(WPARAM(row)),
                Some(LPARAM(LVIS_SELECTED.0 as isize)),
            );
            if sel.0 == 0 {
                continue;
            }
            if let Some(f) = files.get(row) {
                if full_path {
                    out.push_str(&f.path);
                } else {
                    out.push_str(&f.name);
                }
                out.push('\r');
                out.push('\n');
            }
        }
        if out.is_empty() {
            return;
        }
        if OpenClipboard(Some(hwnd)).is_ok() {
            let text = wide(&out);
            if EmptyClipboard().is_ok() {
                if let Ok(h) = GlobalAlloc(GMEM_MOVEABLE, (text.len() + 1) * 2) {
                    let ptr = GlobalLock(h);
                    if !ptr.is_null() {
                        std::ptr::copy_nonoverlapping(text.as_ptr(), ptr as *mut u16, text.len());
                        *(ptr as *mut u16).add(text.len()) = 0;
                        let _ = GlobalUnlock(h);
                        let _ = SetClipboardData(
                            CF_UNICODETEXT.0 as u32,
                            Some(windows::Win32::Foundation::HANDLE(h.0)),
                        );
                    }
                }
            }
            let _ = CloseClipboard();
        }
    }
}

fn open_selected(hwnd: HWND) {
    unsafe {
        let list = GetDlgItem(Some(hwnd), IDC_LIST).unwrap();
        let sel = SendMessageW(
            list,
            LVM_GETNEXTITEM,
            Some(WPARAM(usize::MAX)),
            Some(LPARAM(LVNI_SELECTED as isize)),
        );
        if sel.0 < 0 {
            return;
        }
        let app_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
        if app_ptr == 0 {
            return;
        }
        let app = &*(app_ptr as *const GuiApp);
        let Ok(results) = app.results.lock() else { return };
        let Some(&i) = results.get(sel.0 as usize) else { return };
        let Some(idx) = GLOBAL_INDEX.get() else { return };
        let files = idx.entries();
        if let Some(f) = files.get(i) {
            open_explorer(&f.path);
        }
    }
}

fn open_explorer(path: &str) {
    unsafe {
        let verb = wide("open");
        let file = wide(path);
        let params = wide(&format!("/select,\"{}\"", path));
        let _ = ShellExecuteW(
            None,
            windows::core::PCWSTR(verb.as_ptr()),
            windows::core::PCWSTR(file.as_ptr()),
            windows::core::PCWSTR(params.as_ptr()),
            windows::core::PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

fn format_unix(ts: u64) -> String {
    if ts == 0 {
        return String::new();
    }
    let days = ts / 86400;
    let (y, m, d) = days_to_ymd(days as i64);
    let h = (ts % 86400) / 3600;
    let min = (ts % 3600) / 60;
    format!("{:04}-{:02}-{:02} {:02}:{:02}", y, m, d, h, min)
}

fn days_to_ymd(z: i64) -> (u64, u64, u64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { (y + 1) as u64 } else { y as u64 }, m, d)
}

fn format_attrs(a: u32) -> String {
    let mut s = String::new();
    if a & 0x10 != 0 {
        s.push('D');
    }
    if a & 0x2 != 0 {
        s.push('H');
    }
    if a & 0x4 != 0 {
        s.push('S');
    }
    if a & 0x20 != 0 {
        s.push('A');
    }
    if a & 0x1 != 0 {
        s.push('R');
    }
    s
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}