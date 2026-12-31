//! The window: search box, virtual result list, status bar, tray icon.
//!
//! One process owns the index; every search window has a worker thread, so
//! typing never waits for a search.

mod keys;
mod options;
mod text;
mod window;

use crate::app;
use crate::config::Config;
use crate::index::{Delta, FileIndex};
use crate::shell::wide;
use crate::watcher::LiveUpdates;
use anyhow::Result;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, OnceLock};
use window::Job;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::OleInitialize;
use windows::Win32::UI::Controls::{ICC_BAR_CLASSES, ICC_LISTVIEW_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

/// What the command line asked for.
#[derive(Debug, Default, Clone)]
pub struct Launch {
    pub search: Option<String>,
    /// Start in the tray.
    pub hidden: bool,
    pub new_window: bool,
    pub exit: bool,
    /// Already restarted elevated; do not try again.
    pub elevated: bool,
}

pub(crate) struct App {
    pub index: Arc<FileIndex>,
    pub config: Mutex<Config>,
    pub config_path: PathBuf,
    /// False while the index is loading.
    pub ready: AtomicBool,
    /// Hidden window that owns the tray icon and receives requests.
    hub: AtomicIsize,
    live: Mutex<Option<LiveUpdates>>,
    /// Open search windows, and the channels to their workers.
    pub windows: Mutex<Vec<isize>>,
    pub workers: Mutex<Vec<Sender<Job>>>,
}

static APP: OnceLock<App> = OnceLock::new();

pub(crate) fn app() -> &'static App {
    APP.get().expect("set before any window exists")
}

/// Show or create a search window; lparam: boxed Request.
const WM_REQUEST: u32 = WM_APP + 1;
const WM_TRAY: u32 = WM_APP + 2;
/// To every search window: the index changed.
pub(crate) const WM_INDEX_CHANGED: u32 = WM_APP + 3;
/// To every search window: loading finished.
pub(crate) const WM_INDEX_READY: u32 = WM_APP + 4;

const TRAY_NEW: u32 = 1;
const TRAY_OPTIONS: u32 = 2;
const TRAY_EXIT: u32 = 3;

struct Request {
    search: Option<String>,
    new_window: bool,
    exit: bool,
}

impl App {
    fn hub(&self) -> HWND {
        HWND(self.hub.load(Ordering::Acquire) as *mut _)
    }

    /// Hand a request to the UI thread.
    fn post(&self, r: Request) -> bool {
        let p = Box::into_raw(Box::new(r));
        let sent = unsafe { PostMessageW(Some(self.hub()), WM_REQUEST, WPARAM(0), LPARAM(p as isize)) }.is_ok();
        if !sent {
            drop(unsafe { Box::from_raw(p) });
        }
        sent
    }

    fn broadcast(&self, msg: u32) {
        for &w in self.windows.lock().unwrap().iter() {
            unsafe {
                let _ = PostMessageW(Some(HWND(w as *mut _)), msg, WPARAM(0), LPARAM(0));
            }
        }
    }

    /// Pass a change on to every window's worker.
    pub fn index_changed(&self, delta: Delta) {
        if delta.is_empty() {
            return;
        }
        let delta = Arc::new(delta);
        self.workers.lock().unwrap().retain(|w| w.send(Job::Changed(Arc::clone(&delta))).is_ok());
        self.broadcast(WM_INDEX_CHANGED);
    }

    /// Change the settings and write them to disk.
    pub fn update_config(&self, change: impl FnOnce(&mut Config)) {
        let mut c = self.config.lock().unwrap();
        change(&mut c);
        if let Err(e) = c.save(&self.config_path) {
            drop(c);
            message(None, &format!("Settings were not saved: {e:#}"));
        }
    }

    /// Load or build the index on a background thread, then follow changes.
    pub fn load_index(&'static self, rebuild: bool) {
        self.ready.store(false, Ordering::Release);
        *self.live.lock().unwrap() = None;
        std::thread::spawn(move || {
            let mut cfg = self.config.lock().unwrap().clone();
            if rebuild {
                cfg.indexed.clear();
            }
            let stored = match app::fill_index(&self.index, &cfg) {
                Ok(s) => s,
                Err(e) => {
                    message(None, &format!("The index could not be built: {e:#}"));
                    false
                }
            };
            self.ready.store(true, Ordering::Release);
            self.broadcast(WM_INDEX_READY);
            // Searchable now; what changed since the index was stored follows.
            match app::follow_changes(&self.index, &cfg, move |d| self.index_changed(d)) {
                Ok(l) => *self.live.lock().unwrap() = Some(l),
                Err(e) => eprintln!("live updates unavailable: {e:#}"),
            }
            if !stored {
                self.store_index();
            }
        });
    }

    fn store_index(&self) {
        let mut cfg = self.config.lock().unwrap().clone();
        if app::store_index(&self.index, &mut cfg).is_ok() {
            self.update_config(|c| c.indexed = cfg.indexed);
        }
    }
}

pub(crate) fn message(owner: Option<HWND>, text: &str) {
    let t = wide(text);
    unsafe { MessageBoxW(owner, PCWSTR(t.as_ptr()), w!("Findwren"), MB_OK | MB_ICONINFORMATION) };
}

pub(crate) fn instance() -> HINSTANCE {
    HINSTANCE(unsafe { GetModuleHandleW(None) }.map_or(std::ptr::null_mut(), |m| m.0))
}

/// The embedded program icon at a system metric's size.
pub(crate) fn icon(metric: SYSTEM_METRICS_INDEX) -> HICON {
    unsafe {
        let n = GetSystemMetrics(metric);
        let h = LoadImageW(Some(instance()), PCWSTR(1 as *const u16), IMAGE_ICON, n, n, LR_SHARED);
        HICON(h.map_or(std::ptr::null_mut(), |h| h.0))
    }
}

/// Window side of the pipe: `show`, `exit`, `status`.
fn on_pipe(m: &Value) -> Option<Value> {
    let a = APP.get()?;
    match m["command"].as_str()? {
        "show" => {
            let quiet = m["hidden"] == true && m["search"].is_null();
            let request = Request {
                search: m["search"].as_str().map(String::from),
                new_window: m["new_window"] == true,
                exit: false,
            };
            Some(json!({ "ok": quiet || a.post(request) }))
        }
        "exit" => Some(json!({ "ok": a.post(Request { search: None, new_window: false, exit: true }) })),
        "status" => Some(json!({ "ok": true, "ready": a.ready.load(Ordering::Acquire), "entries": a.index.len() })),
        _ => None,
    }
}

/// Run until the user exits.
pub fn run(cfg: Config, config_path: PathBuf, launch: Launch) -> Result<()> {
    unsafe {
        OleInitialize(None)?;
        let icc = INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_LISTVIEW_CLASSES | ICC_BAR_CLASSES,
        };
        let _ = InitCommonControlsEx(&icc);
    }
    let _ = APP.set(App {
        index: Arc::new(FileIndex::new()),
        config: Mutex::new(cfg.clone()),
        config_path,
        ready: AtomicBool::new(false),
        hub: AtomicIsize::new(0),
        live: Mutex::new(None),
        windows: Mutex::new(Vec::new()),
        workers: Mutex::new(Vec::new()),
    });
    let a = app();
    let hub = create_hub()?;
    a.hub.store(hub.0 as isize, Ordering::Release);
    window::register()?;

    app::serve_pipe(&a.index, || app().ready.load(Ordering::Acquire), on_pipe)?;
    a.load_index(false);
    let problems = app::start_servers(&a.index, &cfg);
    if !launch.hidden || !cfg.show_tray_icon {
        window::create(launch.search.as_deref())?;
    }
    if !problems.is_empty() {
        message(None, &problems.join("\n"));
    }

    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if window::pre_translate(&msg) || options::pre_translate(&msg) {
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    tray(NIM_DELETE);
    if a.ready.load(Ordering::Acquire) {
        a.store_index();
    }
    Ok(())
}

// ------------------------------------------------------------------ tray

fn create_hub() -> Result<HWND> {
    unsafe {
        let class = w!("FindwrenHub");
        let wc = WNDCLASSW { lpfnWndProc: Some(hub_proc), hInstance: instance(), lpszClassName: class, ..Default::default() };
        RegisterClassW(&wc);
        // Not message-only: those do not hear Explorer's restart broadcast.
        let style = WS_OVERLAPPED;
        Ok(CreateWindowExW(WINDOW_EX_STYLE(0), class, w!(""), style, 0, 0, 0, 0, None, None, Some(instance()), None)?)
    }
}

fn tray(action: NOTIFY_ICON_MESSAGE) {
    let mut d = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: app().hub(),
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAY,
        hIcon: icon(SM_CXSMICON),
        ..Default::default()
    };
    for (d, s) in d.szTip.iter_mut().zip("Findwren".encode_utf16()) {
        *d = s;
    }
    unsafe {
        let _ = Shell_NotifyIconW(action, &d);
    }
}

/// Match the tray icon to the settings.
pub(crate) fn refresh_tray() {
    let on = app().config.lock().unwrap().show_tray_icon;
    tray(if on { NIM_ADD } else { NIM_DELETE });
}

fn show_window(search: Option<&str>, new_window: bool) {
    let last = app().windows.lock().unwrap().last().copied();
    match last.filter(|_| !new_window) {
        Some(w) => window::show(HWND(w as *mut _), search),
        None => {
            if let Err(e) = window::create(search) {
                message(None, &format!("{e:#}"));
            }
        }
    }
}

/// Close all windows and leave the message loop.
pub(crate) fn exit() {
    let all = app().windows.lock().unwrap().clone();
    for w in all {
        unsafe {
            let _ = DestroyWindow(HWND(w as *mut _));
        }
    }
    unsafe { PostQuitMessage(0) };
}

fn tray_menu(hwnd: HWND) {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        keys::append(menu, TRAY_NEW, "&New Search Window");
        keys::append(menu, 0, "");
        keys::append(menu, TRAY_OPTIONS, "&Options...");
        keys::append(menu, 0, "");
        keys::append(menu, TRAY_EXIT, "E&xit");
        let mut at = POINT::default();
        let _ = GetCursorPos(&mut at);
        // Needed for the menu to close when clicking elsewhere.
        let _ = SetForegroundWindow(hwnd);
        let id = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, at.x, at.y, None, hwnd, None).0 as u32;
        let _ = DestroyMenu(menu);
        match id {
            TRAY_NEW => show_window(None, true),
            TRAY_OPTIONS => options::open(None),
            TRAY_EXIT => exit(),
            _ => {}
        }
    }
}

unsafe extern "system" fn hub_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    static TASKBAR_CREATED: OnceLock<u32> = OnceLock::new();
    let created = *TASKBAR_CREATED.get_or_init(|| unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) });
    match msg {
        WM_CREATE => {
            unsafe {
                // We are elevated, Explorer is not.
                let _ = ChangeWindowMessageFilterEx(hwnd, created, MSGFLT_ALLOW, None);
                let _ = PostMessageW(Some(hwnd), created, WPARAM(0), LPARAM(0));
            }
            LRESULT(0)
        }
        WM_REQUEST => {
            let r = unsafe { Box::from_raw(lp.0 as *mut Request) };
            if r.exit { exit() } else { show_window(r.search.as_deref(), r.new_window) }
            LRESULT(0)
        }
        WM_TRAY => {
            match lp.0 as u32 {
                WM_LBUTTONDBLCLK => show_window(None, false),
                WM_RBUTTONUP => tray_menu(hwnd),
                _ => {}
            }
            LRESULT(0)
        }
        WM_ENDSESSION if wp.0 != 0 => {
            app().store_index();
            LRESULT(0)
        }
        m if m == created => {
            refresh_tray();
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}
