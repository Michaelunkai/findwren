//! Reading a volume needs administrator rights; the window must not have them,
//! or Explorer would refuse files dragged out of it. So `findwren.exe` starts
//! itself elevated for a moment, only to open the volumes and duplicate the
//! handles into the process that asked.

use crate::config::Config;
use crate::shell::wide;
use crate::{ntfs, pipe};
use anyhow::{Result, anyhow};
use serde_json::{Value, json};
use std::fs::File;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use windows::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, PROCESS_DUP_HANDLE, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW, WaitForSingleObject,
};
use windows::Win32::UI::Shell::{IsUserAnAdmin, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
use windows::core::{PCWSTR, PWSTR, w};

/// Command line switch of the helper: `-lend <letters> <process id>`.
pub const SWITCH: &str = "-lend";

fn pipe_name(pid: u32) -> String {
    format!("{}-{pid}", pipe::PIPE_NAME)
}

/// Get handles for the configured NTFS volumes, if we cannot open them
/// ourselves. On failure indexing walks the folders instead.
pub fn borrow_volumes(cfg: &Config) -> Result<()> {
    if !cfg.use_mft || !cfg.run_as_admin || unsafe { IsUserAnAdmin() }.as_bool() {
        return Ok(());
    }
    let letters: String = cfg
        .roots
        .iter()
        .filter_map(|r| ntfs::volume_letter(&r.to_string_lossy()))
        .filter(|&l| ntfs::is_ntfs(l) && !ntfs::is_lent(l))
        .collect();
    if letters.is_empty() {
        return Ok(());
    }

    static SERVING: Mutex<Option<std::sync::mpsc::Receiver<Value>>> = Mutex::new(None);
    let mut serving = SERVING.lock().unwrap();
    if serving.is_none() {
        let (tx, rx) = channel();
        let tx = Mutex::new(tx);
        pipe::serve(&pipe_name(std::process::id()), Arc::new(move |m| json!({ "ok": tx.lock().unwrap().send(m.clone()).is_ok() })))?;
        *serving = Some(rx);
    }

    let exe = wide(&std::env::current_exe()?.with_file_name("findwren.exe").to_string_lossy());
    let args = wide(&format!("{SWITCH} {letters} {}", std::process::id()));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(exe.as_ptr()),
        lpParameters: PCWSTR(args.as_ptr()),
        ..Default::default()
    };
    unsafe {
        ShellExecuteExW(&mut info).map_err(|_| anyhow!("administrator rights were refused"))?;
        let helper = OwnedHandle::from_raw_handle(info.hProcess.0);
        WaitForSingleObject(HANDLE(helper.as_raw_handle()), 30_000);
    }
    let answer = serving.as_ref().expect("just set").try_recv().map_err(|_| anyhow!("the elevated helper did not answer"))?;
    for (letter, handles) in answer.as_object().into_iter().flatten() {
        let files: Vec<File> = handles
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_u64)
            // The helper duplicated these into this process for us to own.
            .map(|h| unsafe { File::from_raw_handle(h as usize as *mut _) })
            .collect();
        if let (Some(l), false) = (letter.chars().next(), files.is_empty()) {
            ntfs::lend(l, files);
        }
    }
    Ok(())
}

/// The elevated side.
pub fn lend(letters: &str, pid: u32) -> Result<()> {
    unsafe {
        let target = OpenProcess(PROCESS_DUP_HANDLE | PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?;
        let target = OwnedHandle::from_raw_handle(target.0);
        let raw = HANDLE(target.as_raw_handle());
        // Serve only programs from our own folder.
        let mut name = [0u16; 1024];
        let mut n = name.len() as u32;
        QueryFullProcessImageNameW(raw, PROCESS_NAME_WIN32, PWSTR(name.as_mut_ptr()), &mut n)?;
        let theirs = String::from_utf16_lossy(&name[..n as usize]);
        let ours = std::env::current_exe()?;
        if !crate::index::parent_of(&theirs).eq_ignore_ascii_case(crate::index::parent_of(&ours.to_string_lossy())) {
            return Err(anyhow!("{theirs} is not part of Findwren"));
        }

        let mut answer = json!({});
        for l in letters.chars().filter(char::is_ascii_alphabetic) {
            let mut handles = Vec::new();
            for _ in 0..ntfs::LENT_HANDLES {
                let file = ntfs::open_volume(l)?;
                let mut copy = HANDLE::default();
                DuplicateHandle(GetCurrentProcess(), HANDLE(file.as_raw_handle()), raw, &mut copy, 0, false, DUPLICATE_SAME_ACCESS)?;
                handles.push(copy.0 as usize as u64);
            }
            answer[l.to_string()] = json!(handles);
        }
        pipe::ask(&pipe_name(pid), &answer)?;
    }
    Ok(())
}
