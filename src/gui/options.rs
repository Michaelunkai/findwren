//! The options window.

use super::{app, instance, message, refresh_tray};
use crate::config::Config;
use crate::shell::wide;
use std::sync::atomic::{AtomicIsize, Ordering};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{COLOR_3DFACE, DeleteObject, GetSysColorBrush, HGDIOBJ};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

static OPEN: AtomicIsize = AtomicIsize::new(0);

/// Setting key and label. Check boxes first, then text fields.
const CHECKS: [(&str, &str); 7] = [
    ("run_in_background", "Keep running in the background when the window is closed"),
    ("show_tray_icon", "Show an icon in the notification area"),
    ("show_highlighted_search_terms", "Highlight search terms"),
    ("run_as_admin", "Use administrator rights to read the NTFS index"),
    ("use_mft", "Read NTFS volumes directly (much faster)"),
    ("http_server_enabled", "HTTP server"),
    ("etp_server_enabled", "ETP server"),
];
const FIELDS: [(&str, &str); 5] = [
    ("folders", "Index these volumes and folders, separated by |"),
    ("exclude_folders", "Leave out these folders, separated by |"),
    ("server_bindings", "Servers listen on"),
    ("http_server_port", "HTTP server port"),
    ("etp_server_port", "ETP server port"),
];
const FIRST: i32 = 100;

fn value(c: &Config, key: &str) -> String {
    c.pairs().into_iter().find(|(k, _)| *k == key).map(|(_, v)| v).unwrap_or_default()
}

pub fn open(owner: Option<HWND>) {
    let open = OPEN.load(Ordering::Relaxed);
    if open != 0 {
        unsafe {
            let _ = SetForegroundWindow(HWND(open as *mut _));
        }
        return;
    }
    if let Err(e) = create(owner) {
        message(owner, &e.to_string());
    }
}

fn create(owner: Option<HWND>) -> windows::core::Result<()> {
    unsafe {
        let class = w!("FindwrenOptions");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: instance(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hbrBackground: GetSysColorBrush(COLOR_3DFACE),
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassW(&wc);
        let style = WS_CAPTION | WS_SYSMENU | WS_POPUP;
        let title = w!("Findwren Options");
        let k = |n: i32| n * super::window::dpi() / 96;
        let (wide_px, high) = (k(520), k(60 + CHECKS.len() as i32 * 26 + FIELDS.len() as i32 * 50 + 50));
        let hwnd = CreateWindowExW(WS_EX_DLGMODALFRAME, class, title, style, 200, 150, wide_px, high, owner, None, Some(instance()), None)?;
        OPEN.store(hwnd.0 as isize, Ordering::Relaxed);

        let font = super::window::font(0, false);
        let child = |class: PCWSTR, text: &str, style: u32, id: i32, x: i32, y: i32, cx: i32, cy: i32| {
            let t = wide(text);
            let style = WS_CHILD | WS_VISIBLE | WINDOW_STYLE(style);
            let ex = if style.contains(WS_BORDER) { WS_EX_CLIENTEDGE } else { WINDOW_EX_STYLE(0) };
            let h = CreateWindowExW(ex, class, PCWSTR(t.as_ptr()), style & !WS_BORDER, k(x), k(y), k(cx), k(cy), Some(hwnd), Some(HMENU(id as isize as *mut _)), Some(instance()), None);
            if let Ok(h) = h {
                SendMessageW(h, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
            }
            h
        };
        let cfg = app().config.lock().unwrap().clone();
        let mut y = 12;
        for (i, (key, label)) in CHECKS.iter().enumerate() {
            let b = child(w!("BUTTON"), label, BS_AUTOCHECKBOX as u32 | WS_TABSTOP.0, FIRST + i as i32, 14, y, 480, 22)?;
            SendMessageW(b, BM_SETCHECK, Some(WPARAM((value(&cfg, key) == "1") as usize)), None);
            y += 26;
        }
        for (i, (key, label)) in FIELDS.iter().enumerate() {
            child(w!("STATIC"), label, 0, -1, 14, y + 4, 480, 18)?;
            let edit = ES_AUTOHSCROLL as u32 | WS_TABSTOP.0 | WS_BORDER.0;
            child(w!("EDIT"), &value(&cfg, key), edit, FIRST + (CHECKS.len() + i) as i32, 14, y + 22, 480, 24)?;
            y += 50;
        }
        child(w!("BUTTON"), "OK", BS_DEFPUSHBUTTON as u32 | WS_TABSTOP.0, IDOK.0, 310, y + 12, 88, 26)?;
        child(w!("BUTTON"), "Cancel", WS_TABSTOP.0, IDCANCEL.0, 406, y + 12, 88, 26)?;
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
    }
    Ok(())
}

/// Check everything before changing anything.
fn accept(hwnd: HWND) -> anyhow::Result<()> {
    let before = app().config.lock().unwrap().clone();
    let mut c = before.clone();
    unsafe {
        for (i, (key, _)) in CHECKS.iter().enumerate() {
            let b = GetDlgItem(Some(hwnd), FIRST + i as i32)?;
            let on = SendMessageW(b, BM_GETCHECK, None, None).0 == 1;
            c.set(key, if on { "1" } else { "0" })?;
        }
        for (i, (key, _)) in FIELDS.iter().enumerate() {
            let e = GetDlgItem(Some(hwnd), FIRST + (CHECKS.len() + i) as i32)?;
            c.set(key, &super::window::window_text(e))?;
        }
    }
    if c.roots.is_empty() {
        anyhow::bail!("Name at least one volume or folder to index.");
    }
    c.server_bindings.parse::<std::net::IpAddr>().map_err(|_| anyhow::anyhow!("`{}` is not an IP address.", c.server_bindings))?;
    let reindex = c.index_scope() != before.index_scope() || c.use_mft != before.use_mft || c.run_as_admin != before.run_as_admin;
    let servers = |c: &Config| (c.http_server_enabled, c.etp_server_enabled, c.http_server_port, c.etp_server_port, c.server_bindings.clone());
    let restart = servers(&c) != servers(&before);
    app().update_config(|live| *live = c);
    refresh_tray();
    if reindex {
        app().load_index(true);
    }
    if restart {
        message(Some(hwnd), "Server settings take effect the next time Findwren starts.");
    }
    Ok(())
}

pub fn pre_translate(msg: &MSG) -> bool {
    let open = OPEN.load(Ordering::Relaxed);
    open != 0 && unsafe { IsDialogMessageW(HWND(open as *mut _), msg) }.as_bool()
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND if (wp.0 & 0xFFFF) as i32 == IDOK.0 => match accept(hwnd) {
            Ok(()) => unsafe {
                let _ = DestroyWindow(hwnd);
            },
            Err(e) => message(Some(hwnd), &e.to_string()),
        },
        WM_COMMAND if (wp.0 & 0xFFFF) as i32 == IDCANCEL.0 => unsafe {
            let _ = DestroyWindow(hwnd);
        },
        WM_DESTROY => unsafe {
            OPEN.store(0, Ordering::Relaxed);
            if let Ok(ok) = GetDlgItem(Some(hwnd), IDOK.0) {
                let _ = DeleteObject(HGDIOBJ(SendMessageW(ok, WM_GETFONT, None, None).0 as *mut _));
            }
        },
        _ => return unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
    LRESULT(0)
}
