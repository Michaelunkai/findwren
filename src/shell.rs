//! Windows shell operations on result paths: open, context menu, clipboard,
//! drag and drop, delete, properties, icons.

use anyhow::{Result, anyhow};
use std::cell::RefCell;
use std::collections::HashMap;
use windows::Win32::Foundation::{HANDLE, HGLOBAL, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows::Win32::System::Com::{
    CLSCTX_LOCAL_SERVER, CoCreateInstance, CoTaskMemFree, IDataObject, IDispatch, IServiceProvider,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::{CF_HDROP, CF_UNICODETEXT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE, IDropSource};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Controls::HIMAGELIST;
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BSTR, Interface, PCSTR, PCWSTR, PSTR};

/// `C:` alone would mean the current folder of drive C.
fn full(path: &str) -> String {
    if path.ends_with(':') { format!("{path}\\") } else { path.to_string() }
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

// ------------------------------------------------------------------ open

/// Run through the desktop's own Explorer, so programs opened from an elevated
/// Findwren do not inherit its rights.
fn run_as_desktop_user(file: &str, args: &str, dir: &str) -> windows::core::Result<()> {
    unsafe {
        let windows: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_LOCAL_SERVER)?;
        let mut hwnd = 0i32;
        let empty = VARIANT::default();
        let desktop: IDispatch = windows.FindWindowSW(&empty, &empty, SWC_DESKTOP, &mut hwnd, SWFO_NEEDDISPATCH)?;
        let browser: IShellBrowser = desktop.cast::<IServiceProvider>()?.QueryService(&SID_STopLevelBrowser)?;
        let background: IDispatch = browser.QueryActiveShellView()?.GetItemObject(SVGIO_BACKGROUND)?;
        let shell: IShellDispatch2 = background.cast::<IShellFolderViewDual>()?.Application()?.cast()?;
        shell.ShellExecute(
            &BSTR::from(file),
            &VARIANT::from(BSTR::from(args)),
            &VARIANT::from(BSTR::from(dir)),
            &VARIANT::default(),
            &VARIANT::from(SW_SHOWNORMAL.0),
        )
    }
}

fn execute(hwnd: HWND, file: &str, args: &str, dir: &str) -> Result<()> {
    if unsafe { IsUserAnAdmin() }.as_bool() && run_as_desktop_user(file, args, dir).is_ok() {
        return Ok(());
    }
    let (f, a, d) = (wide(file), wide(args), wide(dir));
    let r = unsafe {
        ShellExecuteW(Some(hwnd), PCWSTR::null(), PCWSTR(f.as_ptr()), PCWSTR(a.as_ptr()), PCWSTR(d.as_ptr()), SW_SHOWNORMAL)
    };
    if r.0 as usize > 32 { Ok(()) } else { Err(anyhow!("cannot open {file}")) }
}

pub fn open(hwnd: HWND, path: &str) -> Result<()> {
    execute(hwnd, &full(path), "", &full(crate::index::parent_of(path)))
}

/// Open the containing folder with the item selected.
pub fn reveal(hwnd: HWND, path: &str) -> Result<()> {
    execute(hwnd, "explorer.exe", &format!("/select,\"{}\"", full(path)), "")
}

// ------------------------------------------------------------------ shell items

struct Pidl(*mut ITEMIDLIST);

impl Drop for Pidl {
    fn drop(&mut self) {
        unsafe { CoTaskMemFree(Some(self.0 as *const _)) }
    }
}

fn items(paths: &[String]) -> Result<IShellItemArray> {
    let mut ids = Vec::new();
    for p in paths {
        let (w, mut id) = (wide(&full(p)), std::ptr::null_mut());
        if unsafe { SHParseDisplayName(PCWSTR(w.as_ptr()), None, &mut id, 0, None) }.is_ok() {
            ids.push(Pidl(id));
        }
    }
    if ids.is_empty() {
        return Err(anyhow!("the file no longer exists"));
    }
    let raw: Vec<*const ITEMIDLIST> = ids.iter().map(|p| p.0 as *const _).collect();
    Ok(unsafe { SHCreateShellItemArrayFromIDLists(&raw)? })
}

fn menu_of(paths: &[String]) -> Result<IContextMenu> {
    Ok(unsafe { items(paths)?.BindToHandler(None, &BHID_SFUIObject)? })
}

/// Run a verb such as `properties` on the items.
pub fn invoke(hwnd: HWND, paths: &[String], verb: &str) -> Result<()> {
    unsafe {
        let cm = menu_of(paths)?;
        let menu = CreatePopupMenu()?;
        cm.QueryContextMenu(menu, 0, 1, 0x7FFF, CMF_NORMAL).ok()?;
        let verb = std::ffi::CString::new(verb)?;
        let info = CMINVOKECOMMANDINFO {
            cbSize: std::mem::size_of::<CMINVOKECOMMANDINFO>() as u32,
            hwnd,
            lpVerb: PCSTR(verb.as_ptr() as *const u8),
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        let r = cm.InvokeCommand(&info);
        let _ = DestroyMenu(menu);
        Ok(r?)
    }
}

thread_local! {
    /// The open context menu; its owner-drawn submenus need window messages.
    static OPEN_MENU: RefCell<Option<IContextMenu3>> = const { RefCell::new(None) };
}

/// Forward menu messages to the open shell menu.
pub fn menu_message(msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
    let menu = OPEN_MENU.with_borrow(|m| m.clone())?;
    let mut r = LRESULT(0);
    unsafe { menu.HandleMenuMsg2(msg, wp, lp, Some(&mut r)) }.ok()?;
    Some(r)
}

pub enum MenuChoice {
    None,
    /// One of the caller's own entries.
    Own(u32),
    Rename,
}

/// Explorer's context menu plus `own` entries (ids below 0x1000).
pub fn context_menu(hwnd: HWND, paths: &[String], at: POINT, own: &[(u32, &str)]) -> Result<MenuChoice> {
    const FIRST: u32 = 0x1000;
    unsafe {
        let menu = CreatePopupMenu()?;
        let shell = menu_of(paths).ok();
        let mut at_row = 0;
        if let Some(cm) = &shell {
            let _ = cm.QueryContextMenu(menu, 0, FIRST, 0x7FFF, CMF_CANRENAME | CMF_EXPLORE);
            OPEN_MENU.set(cm.cast().ok());
            // Our entries follow the default one, which opens the file.
            let default = GetMenuDefaultItem(menu, 1, GMDI_USEDISABLED);
            at_row = if default == u32::MAX { 0 } else { default + 1 };
        }
        for (n, (id, text)) in own.iter().enumerate() {
            let t = wide(text);
            let _ = InsertMenuW(menu, at_row + n as u32, MF_BYPOSITION | MF_STRING, *id as usize, PCWSTR(t.as_ptr()));
        }
        let id = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, at.x, at.y, None, hwnd, None).0 as u32;
        let mut choice = MenuChoice::None;
        if id >= FIRST {
            let cm = shell.as_ref().expect("shell entries come from the shell menu");
            let offset = id - FIRST;
            let mut verb = [0u8; 64];
            let named = cm.GetCommandString(offset as usize, GCS_VERBA, None, PSTR(verb.as_mut_ptr()), 64).is_ok();
            if named && verb.starts_with(b"rename\0") {
                choice = MenuChoice::Rename;
            } else {
                let info = CMINVOKECOMMANDINFO {
                    cbSize: std::mem::size_of::<CMINVOKECOMMANDINFO>() as u32,
                    hwnd,
                    lpVerb: PCSTR(offset as usize as *const u8),
                    nShow: SW_SHOWNORMAL.0,
                    ..Default::default()
                };
                let _ = cm.InvokeCommand(&info);
            }
        } else if id != 0 {
            choice = MenuChoice::Own(id);
        }
        OPEN_MENU.set(None);
        let _ = DestroyMenu(menu);
        Ok(choice)
    }
}

/// Drag the items out of the window.
pub fn drag(hwnd: HWND, paths: &[String]) -> Result<()> {
    unsafe {
        let data: IDataObject = items(paths)?.BindToHandler(None, &BHID_DataObject)?;
        let effects = DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK;
        SHDoDragDrop(Some(hwnd), &data, None::<&IDropSource>, effects)?;
    }
    Ok(())
}

/// Recycle or permanently delete; Windows asks first and shows progress.
pub fn delete(hwnd: HWND, paths: &[String], permanently: bool) {
    let mut list: Vec<u16> = paths.iter().flat_map(|p| wide(p)).collect();
    list.push(0);
    let mut op = SHFILEOPSTRUCTW {
        hwnd,
        wFunc: FO_DELETE,
        pFrom: PCWSTR(list.as_ptr()),
        fFlags: (if permanently { 0 } else { FOF_ALLOWUNDO.0 | FOF_WANTNUKEWARNING.0 }) as u16,
        ..Default::default()
    };
    unsafe { SHFileOperationW(&mut op) };
}

/// Rename through the shell, which can ask for administrator rights and undo.
pub fn rename(hwnd: HWND, from: &str, to: &str) -> bool {
    let list = |p: &str| -> Vec<u16> { p.encode_utf16().chain([0, 0]).collect() };
    let (from, to) = (list(from), list(to));
    let mut op = SHFILEOPSTRUCTW {
        hwnd,
        wFunc: FO_RENAME,
        pFrom: PCWSTR(from.as_ptr()),
        pTo: PCWSTR(to.as_ptr()),
        fFlags: FOF_ALLOWUNDO.0 as u16,
        ..Default::default()
    };
    unsafe { SHFileOperationW(&mut op) == 0 && !op.fAnyOperationsAborted.as_bool() }
}

// ------------------------------------------------------------------ clipboard

fn global(bytes: &[u8]) -> Result<HANDLE> {
    unsafe {
        let h: HGLOBAL = GlobalAlloc(GMEM_MOVEABLE, bytes.len())?;
        let p = GlobalLock(h);
        if p.is_null() {
            return Err(anyhow!("out of memory"));
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p as *mut u8, bytes.len());
        let _ = GlobalUnlock(h);
        Ok(HANDLE(h.0))
    }
}

fn set_clipboard(hwnd: Option<HWND>, formats: &[(u32, Vec<u8>)]) -> Result<()> {
    // Clipboard managers hold it for a moment after each change.
    let opened = (0..100).any(|i| {
        if i > 0 {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        unsafe { OpenClipboard(hwnd) }.is_ok()
    });
    if !opened {
        return Err(anyhow!("another program is holding the clipboard"));
    }
    let fill = || -> Result<()> {
        unsafe { EmptyClipboard()? };
        for (format, bytes) in formats {
            unsafe { SetClipboardData(*format, Some(global(bytes)?))? };
        }
        Ok(())
    };
    let r = fill();
    unsafe {
        let _ = CloseClipboard();
    }
    r
}

fn text_bytes(s: &str) -> Vec<u8> {
    wide(s).into_iter().flat_map(u16::to_le_bytes).collect()
}

pub fn copy_text(hwnd: Option<HWND>, text: &str) -> Result<()> {
    set_clipboard(hwnd, &[(CF_UNICODETEXT.0 as u32, text_bytes(text))])
}

/// CF_HDROP: DROPFILES (20 bytes, wide flag set) and a double-null list.
fn hdrop(paths: &[String]) -> Vec<u8> {
    let mut b = Vec::new();
    for v in [20u32, 0, 0, 0, 1] {
        b.extend(v.to_le_bytes());
    }
    paths.iter().for_each(|p| b.extend(text_bytes(p)));
    b.extend([0, 0]);
    b
}

/// Copy or cut files, pasteable in Explorer; as text they are full paths.
pub fn copy_files(hwnd: HWND, paths: &[String], cut: bool) -> Result<()> {
    let effect = unsafe { RegisterClipboardFormatW(windows::core::w!("Preferred DropEffect")) };
    let kind = if cut { DROPEFFECT_MOVE } else { DROPEFFECT_COPY };
    let formats = [
        (CF_HDROP.0 as u32, hdrop(paths)),
        (effect, kind.0.to_le_bytes().to_vec()),
        (CF_UNICODETEXT.0 as u32, text_bytes(&paths.join("\r\n"))),
    ];
    set_clipboard(Some(hwnd), &formats)
}

// ------------------------------------------------------------------ icons

/// Indexes into the system's small-icon list.
#[derive(Default)]
pub struct Icons {
    known: HashMap<String, i32>,
}

impl Icons {
    pub fn image_list() -> HIMAGELIST {
        let mut info = SHFILEINFOW::default();
        let size = std::mem::size_of::<SHFILEINFOW>() as u32;
        let flags = SHGFI_SYSICONINDEX | SHGFI_SMALLICON | SHGFI_USEFILEATTRIBUTES;
        let r = unsafe { SHGetFileInfoW(windows::core::w!(".txt"), FILE_ATTRIBUTE_NORMAL, Some(&mut info), size, flags) };
        HIMAGELIST(r as isize)
    }

    /// Files of one type share an icon; programs and shortcuts have their own.
    pub fn get(&mut self, path: &str, extension: &str, is_file: bool) -> i32 {
        let own = matches!(extension, "exe" | "ico" | "lnk" | "url" | "cur" | "scr" | "msc");
        let key = match (is_file, own) {
            (false, _) => "folder".to_string(),
            (true, true) => path.to_string(),
            (true, false) => format!(".{extension}"),
        };
        if let Some(&i) = self.known.get(&key) {
            return i;
        }
        let look = |name: &str, flags| {
            let (w, mut info) = (wide(name), SHFILEINFOW::default());
            let attributes = if is_file { FILE_ATTRIBUTE_NORMAL } else { FILE_ATTRIBUTE_DIRECTORY };
            let size = std::mem::size_of::<SHFILEINFOW>() as u32;
            let r = unsafe { SHGetFileInfoW(PCWSTR(w.as_ptr()), attributes, Some(&mut info), size, flags) };
            (r != 0).then_some(info.iIcon)
        };
        let base = SHGFI_SYSICONINDEX | SHGFI_SMALLICON;
        let mut icon = if own { look(path, base) } else { None };
        icon = icon.or_else(|| look(&key, base | SHGFI_USEFILEATTRIBUTES));
        if self.known.len() > 50_000 {
            self.known.clear();
        }
        *self.known.entry(key).or_insert(icon.unwrap_or(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hdrop_layout() {
        let b = hdrop(&["C:\\a".into(), "D:\\é".into()]);
        assert_eq!(b[0..4], [20, 0, 0, 0]); // pFiles
        assert_eq!(b[16..20], [1, 0, 0, 0]); // fWide
        let units: Vec<u16> = b[20..].chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        assert_eq!(String::from_utf16(&units).unwrap(), "C:\\a\0D:\\é\0\0");
    }
}
