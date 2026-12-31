//! One search window.

use super::keys::*;
use super::{App, WM_INDEX_CHANGED, WM_INDEX_READY, app, icon, instance, message, options, text};
use crate::api::{self, Request, group_digits};
use crate::config::{Column, Config};
use crate::index::{Delta, FileEntry, SortKey};
use crate::shell::{self, MenuChoice, wide};
use crate::watcher::ChangeBatch;
use anyhow::Result;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::Controls::Dialogs::*;
use windows::Win32::UI::Controls::*;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, PWSTR, w};

const WM_FOUND: u32 = WM_APP + 10;
const REFRESH_TIMER: usize = 1;
/// Restoring more selected rows than this after a live change would be felt.
const MAX_RESELECT: usize = 20_000;
/// Live changes are shown at most once per second.
const REFRESH_MS: u32 = 1000;
/// Menu order of the sort commands.
const SORTS: [SortKey; 8] = [
    SortKey::Name,
    SortKey::Parent,
    SortKey::Size,
    SortKey::Extension,
    SortKey::Modified,
    SortKey::Created,
    SortKey::Attributes,
    SortKey::Accessed,
];

pub enum Job {
    Search { number: u64, request: Request },
    /// Bring the last result up to date, keeping selection and scroll position.
    Refresh { number: u64 },
    Changed(Arc<Delta>),
    /// The window is gone.
    Stop,
}

struct Found {
    number: u64,
    refresh: bool,
    rows: Result<Rows, String>,
    took: Duration,
}

/// A complete result, shared by the window and its worker.
type Rows = Arc<Vec<Arc<FileEntry>>>;

struct Window {
    hwnd: HWND,
    edit: HWND,
    list: HWND,
    status: HWND,
    jobs: Sender<Job>,
    number: Cell<u64>,
    rows: RefCell<Rows>,
    terms: RefCell<Vec<String>>,
    icons: RefCell<shell::Icons>,
    /// Keys of the list's columns, in insertion order.
    columns: RefCell<Vec<SortKey>>,
    fonts: Cell<(HFONT, HFONT)>,
    filter: Cell<usize>,
    refresh_pending: Cell<bool>,
    /// How long the last search or update ran.
    took: Cell<Duration>,
    /// Style and placement to return to from fullscreen.
    fullscreen: Cell<Option<(isize, WINDOWPLACEMENT)>>,
    focus: Cell<HWND>,
    /// Set while we change many rows ourselves: no status update per row.
    quiet: Cell<bool>,
    /// A live update waits for a huge selection to end.
    postponed: Cell<bool>,
    /// Old and new path of a file just renamed here: it stays selected.
    renamed: RefCell<Option<(String, String)>>,
}

pub fn dpi() -> i32 {
    unsafe {
        let dc = GetDC(None);
        let d = GetDeviceCaps(Some(dc), LOGPIXELSX);
        ReleaseDC(None, dc);
        d.max(96)
    }
}

/// The desktop's list font, `zoom` steps larger.
pub fn font(zoom: i32, bold: bool) -> HFONT {
    let mut f = LOGFONTW::default();
    unsafe {
        let p = Some(&mut f as *mut _ as *mut _);
        let _ = SystemParametersInfoW(SPI_GETICONTITLELOGFONT, size_of::<LOGFONTW>() as u32, p, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
        f.lfHeight = -(-f.lfHeight + zoom * dpi() / 96).max(6);
        if bold {
            f.lfWeight = 700;
        }
        CreateFontIndirectW(&f)
    }
}

pub fn window_text(h: HWND) -> String {
    unsafe {
        let mut b = vec![0u16; GetWindowTextLengthW(h) as usize + 1];
        let n = GetWindowTextW(h, &mut b) as usize;
        String::from_utf16_lossy(&b[..n])
    }
}

fn send(h: HWND, msg: u32, wp: usize, lp: isize) -> isize {
    unsafe { SendMessageW(h, msg, Some(WPARAM(wp)), Some(LPARAM(lp))) }.0
}

pub fn register() -> Result<()> {
    unsafe {
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(window_proc),
            hInstance: instance(),
            hIcon: icon(SM_CXICON),
            hIconSm: icon(SM_CXSMICON),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hbrBackground: GetSysColorBrush(COLOR_3DFACE),
            lpszClassName: w!("FindwrenMain"),
            ..Default::default()
        };
        RegisterClassExW(&wc);
    }
    Ok(())
}

pub fn create(search: Option<&str>) -> Result<()> {
    let cfg = app().config.lock().unwrap().clone();
    unsafe {
        let ex = if cfg.ontop { WS_EX_TOPMOST } else { WINDOW_EX_STYLE(0) };
        let (x, y) = visible_position(&cfg);
        let menu = menu_bar(&cfg.bookmarks)?;
        let (class, title) = (w!("FindwrenMain"), w!("Findwren"));
        let style = WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN;
        let hwnd = CreateWindowExW(ex, class, title, style, x, y, cfg.window_wide, cfg.window_high, None, Some(menu), Some(instance()), None)?;

        let child = |ex, class, style: u32| {
            CreateWindowExW(ex, class, w!(""), WS_CHILD | WS_VISIBLE | WINDOW_STYLE(style), 0, 0, 0, 0, Some(hwnd), None, Some(instance()), None)
        };
        let edit = child(WS_EX_CLIENTEDGE, w!("EDIT"), ES_AUTOHSCROLL as u32)?;
        let list_style = LVS_REPORT | LVS_OWNERDATA | LVS_SHOWSELALWAYS | LVS_SHAREIMAGELISTS | LVS_EDITLABELS;
        let list = child(WINDOW_EX_STYLE(0), w!("SysListView32"), list_style)?;
        let status = child(WINDOW_EX_STYLE(0), w!("msctls_statusbar32"), SBARS_SIZEGRIP)?;
        let _ = SetWindowTheme(list, w!("Explorer"), PCWSTR::null());
        let look = (LVS_EX_DOUBLEBUFFER | LVS_EX_HEADERDRAGDROP | LVS_EX_LABELTIP) as isize;
        send(list, LVM_SETEXTENDEDLISTVIEWSTYLE, look as usize, look);
        send(list, LVM_SETIMAGELIST, LVSIL_SMALL as usize, shell::Icons::image_list().0);

        let (jobs, rx) = channel();
        let target = hwnd.0 as isize;
        app().workers.lock().unwrap().push(Sender::clone(&jobs));
        std::thread::spawn(move || search_worker(rx, target, app()));
        let window = Box::new(Window {
            hwnd,
            edit,
            list,
            status,
            jobs,
            number: Cell::new(0),
            rows: Default::default(),
            terms: Default::default(),
            icons: Default::default(),
            columns: Default::default(),
            fonts: Cell::new((HFONT::default(), HFONT::default())),
            filter: Cell::new(0),
            refresh_pending: Cell::new(false),
            took: Cell::new(Duration::ZERO),
            fullscreen: Cell::new(None),
            focus: Cell::new(edit),
            renamed: Default::default(),
            quiet: Cell::new(false),
            postponed: Cell::new(false),
        });
        window.build_columns(&cfg.columns);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(window) as isize);
        app().windows.lock().unwrap().push(target);
        let me = window_of(hwnd).expect("just stored");
        me.apply_zoom(cfg.zoom);
        let _ = ShowWindow(status, if cfg.status_bar_visible { SW_SHOW } else { SW_HIDE });
        if let Some(s) = search {
            set_text(edit, s);
        }
        me.submit(false);
        let _ = ShowWindow(hwnd, if cfg.maximized { SW_SHOWMAXIMIZED } else { SW_SHOWNORMAL });
        show(hwnd, None);
    }
    Ok(())
}

/// The stored position if some monitor still shows it.
fn visible_position(c: &Config) -> (i32, i32) {
    let p = POINT { x: c.window_x + 40, y: c.window_y + 10 };
    let shown = c.window_x != -1 && !unsafe { MonitorFromPoint(p, MONITOR_DEFAULTTONULL) }.is_invalid();
    if shown { (c.window_x, c.window_y) } else { (CW_USEDEFAULT, CW_USEDEFAULT) }
}

/// Bring a window to the front with the search box ready for typing.
pub fn show(hwnd: HWND, search: Option<&str>) {
    let Some(w) = window_of(hwnd) else { return };
    unsafe {
        if let Some(s) = search {
            set_text(w.edit, s);
        }
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let _ = SetForegroundWindow(hwnd);
        w.focus_search();
    }
}

fn set_text(edit: HWND, s: &str) {
    let t = wide(s);
    unsafe {
        let _ = SetWindowTextW(edit, PCWSTR(t.as_ptr()));
    }
}

fn window_of(hwnd: HWND) -> Option<&'static Window> {
    // Set after creation, cleared in WM_NCDESTROY; only the UI thread uses it.
    unsafe {
        let mut class = [0u16; 16];
        let n = GetClassNameW(hwnd, &mut class) as usize;
        if String::from_utf16_lossy(&class[..n]) != "FindwrenMain" {
            return None;
        }
        (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Window).as_ref()
    }
}

fn search_worker(jobs: Receiver<Job>, target: isize, app: &'static App) {
    // The last complete result and the changes since.
    let mut last: Option<(Request, Rows)> = None;
    let mut deltas: Vec<Arc<Delta>> = Vec::new();
    while let Ok(first) = jobs.recv() {
        let mut wanted: Option<(u64, Option<Request>)> = None;
        // Only the latest search matters.
        for job in std::iter::once(first).chain(jobs.try_iter()) {
            match job {
                Job::Changed(d) => deltas.push(d),
                Job::Stop => return,
                Job::Search { number, request } => wanted = Some((number, Some(request))),
                Job::Refresh { number } => wanted = Some((number, wanted.and_then(|w| w.1))),
            }
        }
        // Changes nobody has asked about yet; a new search is cheaper by then.
        if deltas.iter().map(|d| d.added.len() + d.removed.len()).sum::<usize>() > 50_000 {
            last = None;
            deltas.clear();
        }
        let Some((number, request)) = wanted else { continue };
        if !app.ready.load(Ordering::Acquire) {
            continue; // WM_INDEX_READY repeats the search
        }
        let start = Instant::now();
        let refresh = request.is_none();
        let known = last.take();
        let updated = match (&request, &known) {
            (None, Some((r, rows))) => api::update(rows, r, &deltas),
            _ => None,
        };
        let Some(request) = request.or(known.map(|k| k.0)) else {
            unsafe {
                let _ = PostMessageW(Some(HWND(target as *mut _)), WM_INDEX_READY, WPARAM(0), LPARAM(0));
            }
            continue;
        };
        deltas.clear();
        let rows = match updated {
            Some(rows) => Ok(Arc::new(rows)),
            None => api::find(&app.index, &request).map(|(_, r)| Arc::new(r)).map_err(|e| e.to_string()),
        };
        if let Ok(rows) = &rows {
            last = Some((request, Arc::clone(rows)));
        }
        let found = Box::into_raw(Box::new(Found { number, refresh, rows, took: start.elapsed() }));
        if unsafe { PostMessageW(Some(HWND(target as *mut _)), WM_FOUND, WPARAM(0), LPARAM(found as isize)) }.is_err() {
            drop(unsafe { Box::from_raw(found) });
        }
    }
}

impl Window {
    // -------------------------------------------------------------- search

    fn submit(&self, refresh: bool) {
        let cfg = app().config.lock().unwrap().clone();
        let typed = window_text(self.edit);
        let filter = FILTERS[self.filter.get()].1;
        let search = match (filter, typed.trim()) {
            (f, "") => f.to_string(),
            ("", _) => typed.clone(),
            (f, t) => format!("{f} <{t} >"),
        };
        if !refresh {
            *self.terms.borrow_mut() =
                if cfg.show_highlighted_search_terms && !cfg.match_regex { text::highlight_terms(&typed) } else { vec![] };
            let title = if typed.is_empty() { "Findwren".into() } else { format!("{typed} - Findwren") };
            set_text(self.hwnd, &title);
        }
        self.number.set(self.number.get() + 1);
        if refresh {
            let _ = self.jobs.send(Job::Refresh { number: self.number.get() });
            return;
        }
        let request = Request {
            search,
            count: usize::MAX,
            case: cfg.match_case,
            whole_word: cfg.match_whole_word,
            match_path: cfg.match_path,
            regex: cfg.match_regex,
            sort: Some(cfg.sort),
            ascending: cfg.sort_ascending,
            ..Default::default()
        };
        let _ = self.jobs.send(Job::Search { number: self.number.get(), request });
        if !app().ready.load(Ordering::Acquire) {
            self.set_status("Loading index...");
        }
    }

    fn show_found(&self, f: Found) {
        if f.number != self.number.get() {
            return;
        }
        self.took.set(f.took);
        let rows = match f.rows {
            Ok(r) => r,
            Err(e) => {
                *self.rows.borrow_mut() = Rows::default();
                send(self.list, LVM_SETITEMCOUNT, 0, 0);
                self.set_status(&e);
                return;
            }
        };
        if !f.refresh {
            *self.rows.borrow_mut() = rows;
            self.select(None);
            send(self.list, LVM_SETITEMCOUNT, self.rows.borrow().len(), 0);
            send(self.list, LVM_ENSUREVISIBLE, 0, 0);
            self.update_status();
            return;
        }
        let same = {
            let old = self.rows.borrow();
            old.len() == rows.len() && old.iter().zip(rows.iter()).all(|(a, b)| Arc::ptr_eq(a, b))
        };
        if same || self.renaming() {
            return;
        }
        let chosen = send(self.list, LVM_GETSELECTEDCOUNT, 0, 0) as usize;
        let all = chosen > 0 && chosen == self.rows.borrow().len();
        if chosen > MAX_RESELECT && !all {
            self.postponed.set(true);
            return;
        }
        // Rows to select again, and the focused one, by identity; by path only
        // where the entry itself was replaced.
        let selected = if all { vec![] } else { self.selected_rows() };
        let focused = send(self.list, LVM_GETNEXTITEM, usize::MAX, LVNI_FOCUSED as isize);
        let focused = self.rows.borrow().get(focused as usize).cloned();
        let mut by_entry: HashSet<*const FileEntry> = selected.iter().chain(&focused).map(Arc::as_ptr).collect();
        let is_selected: HashSet<*const FileEntry> = selected.iter().map(Arc::as_ptr).collect();
        let focus = focused.as_ref().map(Arc::as_ptr);
        let mut marks: Vec<(usize, bool, bool)> = Vec::new();
        if !by_entry.is_empty() {
            for (i, r) in rows.iter().enumerate() {
                let r = Arc::as_ptr(r);
                if by_entry.remove(&r) {
                    marks.push((i, is_selected.contains(&r), focus == Some(r)));
                }
            }
        }
        if !by_entry.is_empty() {
            let renamed = self.renamed.take();
            let lost: HashMap<&str, (bool, bool)> = selected
                .iter()
                .chain(&focused)
                .filter(|e| by_entry.contains(&Arc::as_ptr(e)))
                .map(|e| {
                    let path = match &renamed {
                        Some((old, new)) if **old == *e.path => new.as_str(),
                        _ => &*e.path,
                    };
                    (path, (is_selected.contains(&Arc::as_ptr(e)), focus == Some(Arc::as_ptr(e))))
                })
                .collect();
            let found = rows.iter().enumerate().filter_map(|(i, r)| lost.get(&*r.path).map(|(s, f)| (i, *s, *f)));
            marks.extend(found);
        }
        *self.rows.borrow_mut() = rows;
        self.quiet.set(true);
        send(self.list, WM_SETREDRAW, 0, 0);
        self.select(None);
        let count = self.rows.borrow().len();
        send(self.list, LVM_SETITEMCOUNT, count, (LVSICF_NOINVALIDATEALL | LVSICF_NOSCROLL) as isize);
        if all {
            self.set_state(-1, LVIS_SELECTED.0, LVIS_SELECTED.0);
        }
        for (i, s, f) in marks {
            let bits = if s || all { LVIS_SELECTED.0 } else { 0 } | if f { LVIS_FOCUSED.0 } else { 0 };
            self.set_state(i as isize, bits, bits);
        }
        send(self.list, WM_SETREDRAW, 1, 0);
        self.quiet.set(false);
        unsafe {
            let _ = InvalidateRect(Some(self.list), None, true);
        }
        self.update_status();
    }

    // -------------------------------------------------------------- list

    fn set_state(&self, item: isize, state: u32, mask: u32) {
        let i = LVITEMW { state: LIST_VIEW_ITEM_STATE_FLAGS(state), stateMask: LIST_VIEW_ITEM_STATE_FLAGS(mask), ..Default::default() };
        send(self.list, LVM_SETITEMSTATE, item as usize, &i as *const _ as isize);
    }

    /// Select one row, or nothing.
    fn select(&self, row: Option<usize>) {
        self.set_state(-1, 0, LVIS_SELECTED.0);
        if let Some(r) = row {
            let bits = LVIS_SELECTED.0 | LVIS_FOCUSED.0;
            self.set_state(r as isize, bits, bits);
            send(self.list, LVM_ENSUREVISIBLE, r, 0);
        }
    }

    fn selected_rows(&self) -> Vec<Arc<FileEntry>> {
        let rows = self.rows.borrow();
        let mut out = Vec::new();
        let mut i = -1isize;
        loop {
            i = send(self.list, LVM_GETNEXTITEM, i as usize, LVNI_SELECTED as isize);
            match rows.get(i as usize) {
                Some(r) if i >= 0 => out.push(Arc::clone(r)),
                _ => return out,
            }
        }
    }

    fn selection(&self) -> Vec<String> {
        self.selected_rows().iter().map(|r| r.path.to_string()).collect()
    }

    fn renaming(&self) -> bool {
        send(self.list, LVM_GETEDITCONTROL, 0, 0) != 0
    }

    fn build_columns(&self, all: &[Column]) {
        while send(self.list, LVM_DELETECOLUMN, 0, 0) != 0 {}
        let mut keys = Vec::new();
        for c in all.iter().filter(|c| c.visible) {
            let mut t = wide(text::column_title(c.key));
            let col = LVCOLUMNW {
                mask: LVCF_FMT | LVCF_WIDTH | LVCF_TEXT,
                fmt: if c.key == SortKey::Size { LVCFMT_RIGHT } else { LVCFMT_LEFT },
                cx: c.width,
                pszText: PWSTR(t.as_mut_ptr()),
                ..Default::default()
            };
            send(self.list, LVM_INSERTCOLUMNW, keys.len(), &col as *const _ as isize);
            keys.push(c.key);
        }
        *self.columns.borrow_mut() = keys;
        self.show_sort_arrow();
    }

    /// Column order and widths as the user left them.
    fn current_columns(&self) -> Vec<Column> {
        let keys = self.columns.borrow();
        let mut order = vec![0i32; keys.len()];
        send(self.list, LVM_GETCOLUMNORDERARRAY, order.len(), order.as_mut_ptr() as isize);
        let mut out: Vec<Column> = order
            .iter()
            .filter_map(|&i| {
                let width = send(self.list, LVM_GETCOLUMNWIDTH, i as usize, 0) as i32;
                Some(Column { key: *keys.get(i as usize)?, width, visible: true })
            })
            .collect();
        let hidden = app().config.lock().unwrap().columns.clone();
        out.extend(hidden.into_iter().filter(|c| !keys.contains(&c.key)).map(|c| Column { visible: false, ..c }));
        out
    }

    fn header(&self) -> HWND {
        HWND(send(self.list, LVM_GETHEADER, 0, 0) as *mut _)
    }

    fn show_sort_arrow(&self) {
        let (sort, ascending) = {
            let c = app().config.lock().unwrap();
            (c.sort, c.sort_ascending)
        };
        for (i, key) in self.columns.borrow().iter().enumerate() {
            let mut item = HDITEMW { mask: HDI_FORMAT, ..Default::default() };
            send(self.header(), HDM_GETITEMW, i, &mut item as *mut _ as isize);
            item.fmt.0 &= !(HDF_SORTUP.0 | HDF_SORTDOWN.0);
            if *key == sort {
                item.fmt.0 |= if ascending { HDF_SORTUP.0 } else { HDF_SORTDOWN.0 };
            }
            send(self.header(), HDM_SETITEMW, i, &item as *const _ as isize);
        }
    }

    fn sort_by(&self, key: SortKey, ascending: bool) {
        app().update_config(|c| (c.sort, c.sort_ascending) = (key, ascending));
        self.show_sort_arrow();
        self.submit(false);
    }

    /// Typing in the list jumps to the next name that starts that way.
    fn find_typed(&self, f: &NMLVFINDITEMW) -> isize {
        if f.lvfi.flags.0 & LVFI_STRING.0 == 0 || f.lvfi.psz.is_null() {
            return -1;
        }
        let typed = unsafe { f.lvfi.psz.to_string() }.unwrap_or_default().to_lowercase();
        let rows = self.rows.borrow();
        let start = (f.iStart.max(0) as usize).min(rows.len());
        let hit = |r: &Arc<FileEntry>| r.name().to_lowercase().starts_with(&typed);
        let below = rows[start..].iter().position(hit).map(|i| i + start);
        below.or_else(|| rows[..start].iter().position(hit)).map_or(-1, |i| i as isize)
    }

    fn fill_cell(&self, item: &mut LVITEMW) {
        let rows = self.rows.borrow();
        let Some(f) = rows.get(item.iItem as usize) else { return };
        if item.mask.0 & LVIF_TEXT.0 != 0 && item.cchTextMax > 0 && !item.pszText.is_null() {
            let Some(&key) = self.columns.borrow().get(item.iSubItem as usize).to_owned() else { return };
            let mut t: Vec<u16> = text::cell(f, key).encode_utf16().collect();
            t.truncate(item.cchTextMax as usize - 1);
            t.push(0);
            unsafe { std::ptr::copy_nonoverlapping(t.as_ptr(), item.pszText.0, t.len()) };
        }
        if item.mask.0 & LVIF_IMAGE.0 != 0 {
            item.iImage = self.icons.borrow_mut().get(&f.path, &f.extension().to_lowercase(), f.is_file);
        }
    }

    /// Draw name and path ourselves where search terms must be bold.
    fn custom_draw(&self, d: &NMLVCUSTOMDRAW) -> u32 {
        let stage = d.nmcd.dwDrawStage;
        if self.terms.borrow().is_empty() {
            return CDRF_DODEFAULT;
        }
        if stage == CDDS_PREPAINT {
            return CDRF_NOTIFYITEMDRAW;
        }
        if stage == CDDS_ITEMPREPAINT {
            return CDRF_NOTIFYSUBITEMDRAW;
        }
        if stage.0 != CDDS_ITEMPREPAINT.0 | CDDS_SUBITEM.0 {
            return CDRF_DODEFAULT;
        }
        let row = d.nmcd.dwItemSpec;
        let key = self.columns.borrow().get(d.iSubItem as usize).copied();
        let paths = app().config.lock().unwrap().match_path || self.terms.borrow().iter().any(|t| t.contains('\\'));
        let selected = send(self.list, LVM_GETITEMSTATE, row, LVIS_SELECTED.0 as isize) != 0;
        let wanted = key == Some(SortKey::Name) || (paths && key == Some(SortKey::Parent));
        let rows = self.rows.borrow();
        let (Some(f), true, false) = (rows.get(row), wanted, selected) else { return CDRF_DODEFAULT };
        let s = text::cell(f, key.expect("checked"));
        let runs = text::runs(&s, &self.terms.borrow());
        if runs.iter().all(|r| !r.1) {
            return CDRF_DODEFAULT;
        }
        let rect = |part: u32| {
            let mut r = RECT { left: part as i32, top: d.iSubItem, ..Default::default() };
            send(self.list, LVM_GETSUBITEMRECT, row, &mut r as *mut _ as isize);
            r
        };
        let mut label = rect(LVIR_LABEL);
        unsafe {
            let dc = d.nmcd.hdc;
            if d.iSubItem == 0 {
                let i = rect(LVIR_ICON);
                let image = self.icons.borrow_mut().get(&f.path, &f.extension().to_lowercase(), f.is_file);
                let n = GetSystemMetrics(SM_CYSMICON);
                let _ = ImageList_Draw(shell::Icons::image_list(), image, dc, i.left, i.top + (i.bottom - i.top - n) / 2, ILD_TRANSPARENT);
            }
            SetBkMode(dc, TRANSPARENT);
            let k = dpi() / 96;
            label.left += if d.iSubItem == 0 { 2 } else { 6 } * k.max(1);
            label.right -= 4;
            let (normal, bold) = self.fonts.get();
            let mut x = label.left;
            for (i, (t, hit)) in runs.iter().enumerate() {
                let old = SelectObject(dc, HGDIOBJ(if *hit { bold } else { normal }.0));
                let mut u: Vec<u16> = t.encode_utf16().collect();
                let mut size = SIZE::default();
                let _ = GetTextExtentPoint32W(dc, &u, &mut size);
                let mut r = RECT { left: x, ..label };
                let last = i + 1 == runs.len() || x + size.cx > label.right;
                let ellipsis = if last { DT_END_ELLIPSIS } else { DRAW_TEXT_FORMAT(0) };
                DrawTextW(dc, &mut u, &mut r, DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | ellipsis);
                SelectObject(dc, old);
                x += size.cx;
                if x >= label.right {
                    break;
                }
            }
        }
        CDRF_SKIPDEFAULT
    }

    // -------------------------------------------------------------- status

    fn set_status(&self, s: &str) {
        let t = wide(s);
        send(self.status, SB_SETTEXTW, 0, t.as_ptr() as isize);
    }

    fn update_status(&self) {
        let n = send(self.list, LVM_GETSELECTEDCOUNT, 0, 0) as u64;
        let total = self.rows.borrow().len() as u64;
        let text = match n {
            0 => format!("{} object{}", group_digits(total), if total == 1 { "" } else { "s" }),
            1 => match self.selected_rows().first() {
                Some(f) if f.is_file => format!(
                    "{}   |   Size: {}   |   Date Modified: {}   |   Path: {}",
                    f.name(), text::size_kb(f.size), text::local_time(f.modified), text::folder(f)
                ),
                Some(f) => format!("{}   |   Date Modified: {}   |   Path: {}", f.name(), text::local_time(f.modified), text::folder(f)),
                None => String::new(),
            },
            _ => format!("{} of {} objects selected", group_digits(n), group_digits(total)),
        };
        if app().ready.load(Ordering::Acquire) {
            self.set_status(&text);
        }
    }

    // -------------------------------------------------------------- window

    fn layout(&self) {
        unsafe {
            let mut r = RECT::default();
            let _ = GetClientRect(self.hwnd, &mut r);
            send(self.status, WM_SIZE, 0, 0);
            let mut s = RECT::default();
            if app().config.lock().unwrap().status_bar_visible {
                let _ = GetWindowRect(self.status, &mut s);
            }
            let k = dpi();
            let mut m = TEXTMETRICW::default();
            let dc = GetDC(Some(self.edit));
            let old = SelectObject(dc, HGDIOBJ(self.fonts.get().0.0));
            let _ = GetTextMetricsW(dc, &mut m);
            SelectObject(dc, old);
            ReleaseDC(Some(self.edit), dc);
            let (gap, high) = (6 * k / 96, m.tmHeight + 8 * k / 96);
            let top = gap * 2 + high;
            let _ = MoveWindow(self.edit, gap, gap, (r.right - 2 * gap).max(0), high, true);
            let _ = MoveWindow(self.list, 0, top, r.right, (r.bottom - top - (s.bottom - s.top)).max(0), true);
        }
    }

    fn apply_zoom(&self, zoom: i32) {
        let old = self.fonts.replace((font(zoom, false), font(zoom, true)));
        let new = self.fonts.get().0.0 as usize;
        send(self.edit, WM_SETFONT, new, 1);
        send(self.list, WM_SETFONT, new, 1);
        unsafe {
            let _ = DeleteObject(HGDIOBJ(old.0.0));
            let _ = DeleteObject(HGDIOBJ(old.1.0));
        }
        self.layout();
    }

    fn focus_search(&self) {
        unsafe {
            let _ = SetFocus(Some(self.edit));
        }
        send(self.edit, EM_SETSEL, 0, -1);
    }

    fn focus_list(&self) {
        if send(self.list, LVM_GETSELECTEDCOUNT, 0, 0) == 0 && !self.rows.borrow().is_empty() {
            self.select(Some(0));
        }
        unsafe {
            let _ = SetFocus(Some(self.list));
        }
    }

    fn toggle_fullscreen(&self) {
        unsafe {
            match self.fullscreen.take() {
                Some((style, place)) => {
                    SetWindowLongPtrW(self.hwnd, GWL_STYLE, style);
                    let _ = SetWindowPlacement(self.hwnd, &place);
                }
                None => {
                    let mut place = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
                    let _ = GetWindowPlacement(self.hwnd, &mut place);
                    let style = GetWindowLongPtrW(self.hwnd, GWL_STYLE);
                    self.fullscreen.set(Some((style, place)));
                    let mut m = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
                    let _ = GetMonitorInfoW(MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST), &mut m);
                    SetWindowLongPtrW(self.hwnd, GWL_STYLE, style & !(WS_OVERLAPPEDWINDOW.0 as isize));
                    let r = m.rcMonitor;
                    let _ = SetWindowPos(self.hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_FRAMECHANGED | SWP_NOZORDER);
                }
            }
        }
    }

    fn save_layout(&self) {
        let mut p = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
        let columns = self.current_columns();
        let fullscreen = self.fullscreen.get();
        unsafe {
            let _ = GetWindowPlacement(self.hwnd, &mut p);
        }
        let p = fullscreen.map_or(p, |f| f.1);
        let r = p.rcNormalPosition;
        app().update_config(|c| {
            c.columns = columns;
            (c.window_x, c.window_y) = (r.left, r.top);
            (c.window_wide, c.window_high) = (r.right - r.left, r.bottom - r.top);
            c.maximized = p.showCmd == SW_SHOWMAXIMIZED.0 as u32;
        });
    }

    fn refresh_menu_checks(&self) {
        let menu = unsafe { GetMenu(self.hwnd) };
        let c = app().config.lock().unwrap().clone();
        for (id, on) in [
            (STATUS_BAR, c.status_bar_visible),
            (MATCH_CASE, c.match_case),
            (MATCH_WHOLE_WORD, c.match_whole_word),
            (MATCH_PATH, c.match_path),
            (ENABLE_REGEX, c.match_regex),
            (ON_TOP, c.ontop),
            (FULLSCREEN, self.fullscreen.get().is_some()),
            (SORT_ASCENDING, c.sort_ascending),
            (SORT_DESCENDING, !c.sort_ascending),
        ] {
            check(menu, id, on);
        }
        SORTS.iter().enumerate().for_each(|(i, k)| check(menu, SORT_FIRST + i as u32, *k == c.sort));
        (0..FILTERS.len()).for_each(|i| check(menu, FILTER_FIRST + i as u32, i == self.filter.get()));
    }

    /// Every window shows the same bookmarks.
    fn rebuild_menus(&self) {
        let marks = app().config.lock().unwrap().bookmarks.clone();
        for &w in app().windows.lock().unwrap().iter() {
            let h = HWND(w as *mut _);
            if let Ok(m) = menu_bar(&marks) {
                unsafe {
                    let old = GetMenu(h);
                    let _ = SetMenu(h, Some(m));
                    let _ = DestroyMenu(old);
                }
            }
        }
    }

    // -------------------------------------------------------------- actions

    fn report(&self, r: Result<()>) {
        if let Err(e) = r {
            message(Some(self.hwnd), &format!("{e:#}"));
        }
    }

    /// Show the effect of our own file operation without waiting for the watcher.
    fn files_changed(&self, removed: Vec<String>, added: Vec<String>) {
        // Paths that still exist (a cancelled delete) are kept by listing them as added.
        let delta = app().index.apply_batch(&ChangeBatch { added: [removed, added].concat(), ..Default::default() });
        app().index_changed(delta);
        self.submit(true);
    }

    fn rename(&self, row: usize, name: &str) {
        let Some(f) = self.rows.borrow().get(row).cloned() else { return };
        if name.is_empty() || name == f.name() {
            return;
        }
        if name.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|']) {
            return message(Some(self.hwnd), "A file name cannot contain \\ / : * ? \" < > |");
        }
        let to = format!("{}\\{name}", f.parent());
        // std::fs::rename would silently replace an existing file.
        if !to.eq_ignore_ascii_case(&f.path) && std::path::Path::new(&to).exists() {
            return message(Some(self.hwnd), &format!("{to} already exists."));
        }
        // The shell reports problems itself.
        if shell::rename(self.hwnd, &f.path, &to) {
            *self.renamed.borrow_mut() = Some((f.path.to_string(), to.clone()));
            app().index_changed(app().index.apply_changes(&[f.path.to_string()], vec![]));
            self.files_changed(vec![], vec![to]);
        }
    }

    fn open_selected(&self) {
        let paths = self.selection();
        if paths.len() > 16 {
            let t = wide(&format!("Open {} files?", paths.len()));
            let r = unsafe { MessageBoxW(Some(self.hwnd), PCWSTR(t.as_ptr()), w!("Findwren"), MB_YESNO | MB_ICONQUESTION) };
            if r != IDYES {
                return;
            }
        }
        for p in &paths {
            self.report(shell::open(self.hwnd, p));
        }
    }

    fn context_menu(&self, lp: LPARAM) {
        let mut at = POINT { x: lp.0 as i16 as i32, y: (lp.0 >> 16) as i16 as i32 };
        if lp.0 != -1 && unsafe { WindowFromPoint(at) } == self.header() {
            return self.column_menu(at);
        }
        let paths = self.selection();
        if paths.is_empty() {
            return;
        }
        if lp.0 == -1 {
            let row = send(self.list, LVM_GETNEXTITEM, usize::MAX, LVNI_SELECTED as isize);
            let mut r = RECT { left: LVIR_LABEL as i32, ..Default::default() };
            send(self.list, LVM_GETITEMRECT, row as usize, &mut r as *mut _ as isize);
            at = POINT { x: r.left, y: r.bottom };
            unsafe {
                let _ = ClientToScreen(self.list, &mut at);
            }
        }
        let own = [(OPEN_PATH, "Open Path"), (COPY_FULL_PATH, "Copy Full Name to Clipboard")];
        match shell::context_menu(self.hwnd, &paths, at, &own) {
            Ok(MenuChoice::Own(id)) => self.command(id),
            Ok(MenuChoice::Rename) => self.command(RENAME),
            // A shell verb may have changed the files; the watcher shows it.
            Ok(MenuChoice::None) => {}
            Err(e) => self.report(Err(e)),
        }
    }

    fn column_menu(&self, at: POINT) {
        let all = self.current_columns();
        unsafe {
            let Ok(menu) = CreatePopupMenu() else { return };
            for (i, k) in SORTS.iter().enumerate().skip(1) {
                append(menu, COLUMN_FIRST + i as u32, text::column_title(*k));
                check(menu, COLUMN_FIRST + i as u32, all.iter().any(|c| c.key == *k && c.visible));
            }
            let id = TrackPopupMenu(menu, TPM_RETURNCMD, at.x, at.y, None, self.hwnd, None).0 as u32;
            let _ = DestroyMenu(menu);
            let Some(&key) = id.checked_sub(COLUMN_FIRST).and_then(|i| SORTS.get(i as usize)) else { return };
            let all: Vec<Column> =
                all.into_iter().map(|c| if c.key == key { Column { visible: !c.visible, ..c } } else { c }).collect();
            self.build_columns(&all);
            app().update_config(|c| c.columns = all);
            let _ = InvalidateRect(Some(self.list), None, true);
        }
    }

    fn export(&self) {
        let mut file = [0u16; 1024];
        let types = wide("CSV files (*.csv)\0*.csv\0Text files (*.txt)\0*.txt\0");
        let mut o = OPENFILENAMEW {
            lStructSize: size_of::<OPENFILENAMEW>() as u32,
            hwndOwner: self.hwnd,
            lpstrFilter: PCWSTR(types.as_ptr()),
            lpstrFile: PWSTR(file.as_mut_ptr()),
            nMaxFile: file.len() as u32,
            lpstrDefExt: w!("csv"),
            Flags: OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST,
            ..Default::default()
        };
        if !unsafe { GetSaveFileNameW(&mut o) }.as_bool() {
            return;
        }
        let path = String::from_utf16_lossy(file.split(|&c| c == 0).next().unwrap_or(&[]));
        let out = export_text(&self.rows.borrow(), path.to_lowercase().ends_with(".csv"));
        self.report(std::fs::write(&path, out).map_err(Into::into));
    }

    fn toggle(&self, change: impl FnOnce(&mut Config)) {
        app().update_config(change);
        self.submit(false);
    }

    fn command(&self, id: u32) {
        let config = || app().config.lock().unwrap().clone();
        match id {
            NEW_WINDOW => self.report(create(None)),
            CLOSE => unsafe {
                let _ = PostMessageW(Some(self.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            },
            EXPORT => self.export(),
            EXIT => super::exit(),
            OPEN => self.open_selected(),
            OPEN_PATH => self.selection().iter().take(16).for_each(|p| self.report(shell::reveal(self.hwnd, p))),
            PROPERTIES if !self.selection().is_empty() => self.report(shell::invoke(self.hwnd, &self.selection(), "properties")),
            RENAME => {
                let row = send(self.list, LVM_GETNEXTITEM, usize::MAX, LVNI_SELECTED as isize);
                if row >= 0 {
                    unsafe {
                        let _ = SetFocus(Some(self.list));
                    }
                    send(self.list, LVM_EDITLABELW, row as usize, 0);
                }
            }
            DELETE | DELETE_PERMANENTLY => {
                let paths = self.selection();
                if !paths.is_empty() {
                    shell::delete(self.hwnd, &paths, id == DELETE_PERMANENTLY);
                    self.files_changed(paths, vec![]);
                }
            }
            COPY_FULL_PATH | COPY_NAME => {
                let rows = self.selected_rows();
                let lines: Vec<&str> = rows.iter().map(|r| if id == COPY_NAME { r.name() } else { &*r.path }).collect();
                if !lines.is_empty() {
                    self.report(shell::copy_text(Some(self.hwnd), &lines.join("\r\n")));
                }
            }
            CUT | COPY => {
                let paths = self.selection();
                if !paths.is_empty() {
                    self.report(shell::copy_files(self.hwnd, &paths, id == CUT));
                }
            }
            SELECT_ALL => self.set_state(-1, LVIS_SELECTED.0, LVIS_SELECTED.0),
            INVERT_SELECTION => {
                let count = self.rows.borrow().len();
                let on: Vec<bool> =
                    (0..count).map(|i| send(self.list, LVM_GETITEMSTATE, i, LVIS_SELECTED.0 as isize) != 0).collect();
                // Change whichever rows are fewer one by one.
                let most = on.iter().filter(|s| **s).count() * 2 < count;
                self.quiet.set(true);
                send(self.list, WM_SETREDRAW, 0, 0);
                self.set_state(-1, if most { LVIS_SELECTED.0 } else { 0 }, LVIS_SELECTED.0);
                for (i, _) in on.iter().enumerate().filter(|(_, s)| **s == most) {
                    self.set_state(i as isize, if most { 0 } else { LVIS_SELECTED.0 }, LVIS_SELECTED.0);
                }
                send(self.list, WM_SETREDRAW, 1, 0);
                self.quiet.set(false);
                unsafe {
                    let _ = InvalidateRect(Some(self.list), None, true);
                }
                self.update_status();
            }
            STATUS_BAR => {
                app().update_config(|c| c.status_bar_visible ^= true);
                unsafe {
                    let _ = ShowWindow(self.status, if config().status_bar_visible { SW_SHOW } else { SW_HIDE });
                }
                self.layout();
            }
            SIZE_SMALL | SIZE_MEDIUM | SIZE_LARGE => {
                let w = [512, 640, 768][(id - SIZE_SMALL) as usize] * dpi() / 96;
                unsafe {
                    let _ = ShowWindow(self.hwnd, SW_RESTORE);
                    let _ = SetWindowPos(self.hwnd, None, 0, 0, w, w * 7 / 9, SWP_NOMOVE | SWP_NOZORDER);
                }
            }
            ZOOM_IN | ZOOM_OUT | ZOOM_RESET => {
                let zoom = match id {
                    ZOOM_IN => (config().zoom + 1).min(27),
                    ZOOM_OUT => (config().zoom - 1).max(-6),
                    _ => 0,
                };
                app().update_config(|c| c.zoom = zoom);
                self.apply_zoom(zoom);
            }
            SORT_ASCENDING | SORT_DESCENDING => self.sort_by(config().sort, id == SORT_ASCENDING),
            REFRESH => self.submit(true),
            FULLSCREEN => self.toggle_fullscreen(),
            ON_TOP => {
                app().update_config(|c| c.ontop ^= true);
                let after = if config().ontop { HWND_TOPMOST } else { HWND_NOTOPMOST };
                unsafe {
                    let _ = SetWindowPos(self.hwnd, Some(after), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
                }
            }
            HOME => {
                self.filter.set(0);
                set_text(self.edit, "");
                self.submit(false);
                self.focus_search();
            }
            MATCH_CASE => self.toggle(|c| c.match_case ^= true),
            MATCH_WHOLE_WORD => self.toggle(|c| c.match_whole_word ^= true),
            MATCH_PATH => self.toggle(|c| c.match_path ^= true),
            ENABLE_REGEX => self.toggle(|c| c.match_regex ^= true),
            ADD_BOOKMARK | REMOVE_BOOKMARK => {
                let s = window_text(self.edit).trim().to_string();
                if !s.is_empty() {
                    app().update_config(|c| {
                        c.bookmarks.retain(|(_, b)| *b != s);
                        if id == ADD_BOOKMARK {
                            c.bookmarks.push((s.clone(), s));
                        }
                    });
                    self.rebuild_menus();
                }
            }
            OPTIONS => options::open(Some(self.hwnd)),
            REBUILD => {
                app().load_index(true);
                self.set_status("Building index...");
            }
            HELP => message(Some(self.hwnd), HELP_TEXT),
            ABOUT => message(
                Some(self.hwnd),
                concat!("Findwren ", env!("CARGO_PKG_VERSION"), "\nInstant file search for Windows.\n\nWorks like Everything by voidtools, but is not made by or affiliated with voidtools."),
            ),
            FOCUS_SEARCH => self.focus_search(),
            FOCUS_LIST => self.focus_list(),
            FIT_COLUMNS => (0..self.columns.borrow().len()).for_each(|i| {
                send(self.list, LVM_SETCOLUMNWIDTH, i, LVSCW_AUTOSIZE as isize);
            }),
            DELETE_WORD => self.delete_word(),
            CONTEXT_MENU => self.context_menu(LPARAM(-1)),
            _ if id >= BOOKMARK_FIRST => {
                if let Some((_, s)) = config().bookmarks.get((id - BOOKMARK_FIRST) as usize) {
                    set_text(self.edit, s);
                }
            }
            _ if id >= FILTER_FIRST => {
                self.filter.set(((id - FILTER_FIRST) as usize).min(FILTERS.len() - 1));
                self.submit(false);
            }
            _ if id >= SORT_FIRST => {
                if let Some(&k) = SORTS.get((id - SORT_FIRST) as usize) {
                    let c = config();
                    self.sort_by(k, c.sort != k || !c.sort_ascending);
                }
            }
            _ => {}
        }
    }

    fn delete_word(&self) {
        let (mut start, mut end) = (0u32, 0u32);
        send(self.edit, EM_GETSEL, &mut start as *mut _ as usize, &mut end as *mut _ as isize);
        if start == end {
            let t: Vec<char> = window_text(self.edit).chars().collect();
            let mut i = (start as usize).min(t.len());
            while i > 0 && t[i - 1].is_whitespace() {
                i -= 1;
            }
            while i > 0 && !t[i - 1].is_whitespace() {
                i -= 1;
            }
            send(self.edit, EM_SETSEL, i, end as isize);
        }
        let empty = [0u16];
        send(self.edit, EM_REPLACESEL, 1, empty.as_ptr() as isize);
    }

    fn notify(&self, lp: LPARAM) -> Option<isize> {
        let h = unsafe { &*(lp.0 as *const NMHDR) };
        if h.hwndFrom != self.list {
            return None;
        }
        match h.code {
            LVN_GETDISPINFOW => self.fill_cell(unsafe { &mut (*(lp.0 as *mut NMLVDISPINFOW)).item }),
            NM_CUSTOMDRAW => return Some(self.custom_draw(unsafe { &*(lp.0 as *const NMLVCUSTOMDRAW) }) as isize),
            // Below the last row there is nothing to open.
            NM_DBLCLK if unsafe { (*(lp.0 as *const NMITEMACTIVATE)).iItem } >= 0 => self.open_selected(),
            LVN_ODFINDITEMW => return Some(self.find_typed(unsafe { &*(lp.0 as *const NMLVFINDITEMW) })),
            LVN_ITEMCHANGED | LVN_ODSTATECHANGED if !self.quiet.get() => {
                self.update_status();
                if self.postponed.get() && send(self.list, LVM_GETSELECTEDCOUNT, 0, 0) as usize <= MAX_RESELECT {
                    self.postponed.set(false);
                    self.submit(true);
                }
            }
            LVN_BEGINDRAG => {
                let _ = shell::drag(self.hwnd, &self.selection());
            }
            LVN_COLUMNCLICK => {
                let i = unsafe { (*(lp.0 as *const NMLISTVIEW)).iSubItem };
                let key = self.columns.borrow().get(i as usize).copied()?;
                let c = app().config.lock().unwrap().clone();
                self.sort_by(key, c.sort != key || !c.sort_ascending);
            }
            LVN_ENDLABELEDITW => {
                let item = unsafe { &(*(lp.0 as *const NMLVDISPINFOW)).item };
                if !item.pszText.is_null() {
                    let name = unsafe { item.pszText.to_string() }.unwrap_or_default();
                    self.rename(item.iItem as usize, name.trim());
                }
            }
            _ => return None,
        }
        Some(0)
    }
}

/// CSV with a header, or plain full paths.
fn export_text(rows: &[Arc<FileEntry>], csv: bool) -> String {
    let mut out = String::new();
    if csv {
        out.push_str("\u{feff}Name,Path,Size,Date Modified\r\n");
    }
    for r in rows {
        if csv {
            let q = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
            let size = if r.is_file { r.size.to_string() } else { String::new() };
            out.push_str(&format!("{},{},{size},{}\r\n", q(r.name()), q(&text::folder(r)), q(&text::local_time(r.modified))));
        } else {
            out.push_str(&r.path);
            out.push_str("\r\n");
        }
    }
    out
}

/// Keyboard shortcuts. True when the message was used.
pub fn pre_translate(msg: &MSG) -> bool {
    if msg.message != WM_KEYDOWN && msg.message != WM_SYSKEYDOWN {
        return false;
    }
    let Some(w) = window_of(unsafe { GetAncestor(msg.hwnd, GA_ROOT) }) else { return false };
    // Also excludes the edit box of a rename.
    let list = msg.hwnd == w.list;
    if !list && msg.hwnd != w.edit {
        return false;
    }
    if let Some(id) = command_for(msg.wParam.0 as u32, list) {
        w.command(id);
        return true;
    }
    match msg.wParam.0 {
        0x09 => {
            if list { w.focus_search() } else { w.focus_list() }
            true
        }
        // Page and arrow keys move from the search box into the results.
        0x21 | 0x22 | 0x26 | 0x28 if !list => {
            let fresh = send(w.list, LVM_GETSELECTEDCOUNT, 0, 0) == 0;
            w.focus_list();
            if !fresh {
                send(w.list, WM_KEYDOWN, msg.wParam.0, msg.lParam.0);
            }
            true
        }
        _ => false,
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let default = || unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
    let Some(w) = window_of(hwnd) else { return default() };
    match msg {
        WM_SIZE => w.layout(),
        WM_COMMAND if lp.0 == w.edit.0 as isize => {
            if (wp.0 >> 16) as u32 == EN_CHANGE {
                w.submit(false);
            }
        }
        WM_COMMAND if lp.0 == 0 => w.command((wp.0 & 0xFFFF) as u32),
        WM_NOTIFY => return w.notify(lp).map_or_else(default, LRESULT),
        WM_FOUND => w.show_found(*unsafe { Box::from_raw(lp.0 as *mut Found) }),
        WM_INDEX_READY => w.submit(false),
        WM_INDEX_CHANGED => {
            if !w.refresh_pending.replace(true) {
                // Keep the cost of a huge list below a few percent.
                let wait = (w.took.get().as_millis() as u32 * 20).clamp(REFRESH_MS, 5 * REFRESH_MS);
                unsafe { SetTimer(Some(hwnd), REFRESH_TIMER, wait, None) };
            }
        }
        WM_TIMER if wp.0 == REFRESH_TIMER => {
            // A minimised window catches up when it is restored.
            if !unsafe { IsIconic(hwnd) }.as_bool() {
                unsafe {
                    let _ = KillTimer(Some(hwnd), REFRESH_TIMER);
                }
                w.refresh_pending.set(false);
                w.submit(true);
            }
        }
        WM_CONTEXTMENU if [w.list, w.header()].contains(&HWND(wp.0 as *mut _)) => w.context_menu(lp),
        WM_INITMENUPOPUP | WM_DRAWITEM | WM_MEASUREITEM | WM_MENUCHAR => {
            if let Some(r) = shell::menu_message(msg, wp, lp) {
                return r;
            }
            w.refresh_menu_checks();
            return default();
        }
        WM_ACTIVATE if wp.0 & 0xFFFF == 0 => {
            let f = unsafe { GetFocus() };
            if f == w.list || f == w.edit {
                w.focus.set(f);
            }
        }
        WM_SETFOCUS => unsafe {
            let _ = SetFocus(Some(w.focus.get()));
        },
        WM_DESTROY => {
            w.save_layout();
            let _ = w.jobs.send(Job::Stop);
            let left = {
                let mut all = app().windows.lock().unwrap();
                all.retain(|&h| h != hwnd.0 as isize);
                all.len()
            };
            let c = app().config.lock().unwrap().clone();
            if left == 0 && !(c.run_in_background && c.show_tray_icon) {
                super::exit();
            }
        }
        WM_NCDESTROY => unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            let (normal, bold) = w.fonts.get();
            let _ = DeleteObject(HGDIOBJ(normal.0));
            let _ = DeleteObject(HGDIOBJ(bold.0));
            drop(Box::from_raw(w as *const Window as *mut Window));
            return default();
        },
        _ => return default(),
    }
    LRESULT(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exports() {
        let mut f = FileEntry::new("C:\\a,b\\x \"1\".txt", true, 2);
        f.size = 7;
        let rows = [Arc::new(f)];
        assert_eq!(export_text(&rows, false), "C:\\a,b\\x \"1\".txt\r\n");
        assert_eq!(export_text(&rows, true), "\u{feff}Name,Path,Size,Date Modified\r\n\"x \"\"1\"\".txt\",\"C:\\a,b\",7,\"\"\r\n");
    }
}
