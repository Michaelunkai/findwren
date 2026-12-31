//! `findwren.exe`: the window. See `fw.exe` for the command line.
#![windows_subsystem = "windows"]

use findwren::config::Config;
use findwren::gui::{self, Launch};
use findwren::{pipe, shell};
use serde_json::json;
use std::path::{Path, PathBuf};
use windows::Win32::UI::Shell::{IsUserAnAdmin, ShellExecuteW};
use windows::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow, MB_ICONERROR, MB_OK, MessageBoxW, SW_SHOWNORMAL};
use windows::core::{PCWSTR, w};

/// Options may start with `-` or `/`. A bare argument is a search, or a folder
/// to search in.
fn parse(args: &[String]) -> (Launch, Option<PathBuf>) {
    let mut l = Launch::default();
    let mut config = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let name = a.strip_prefix('-').or(a.strip_prefix('/')).unwrap_or("").trim_start_matches('-').to_lowercase();
        let mut value = || it.next().cloned().unwrap_or_default();
        match name.as_str() {
            "s" | "search" => l.search = Some(value()),
            "p" | "path" => l.search = Some(format!("\"{}\\\" ", value().trim_end_matches('\\'))),
            "config" => config = Some(PathBuf::from(value())),
            "startup" => l.hidden = true,
            "newwindow" | "new-window" => l.new_window = true,
            "exit" | "quit" => l.exit = true,
            "elevated" => l.elevated = true,
            _ if Path::new(a).is_dir() => l.search = Some(format!("\"{}\\\" ", a.trim_end_matches('\\'))),
            _ => l.search = Some(a.clone()),
        }
    }
    (l, config)
}

/// Start again with administrator rights. False when that was refused.
fn restart_elevated(args: &[String]) -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    let quoted: Vec<String> = args.iter().map(|a| format!("\"{}\"", a.replace('"', "\\\""))).collect();
    let (exe, args) = (shell::wide(&exe.to_string_lossy()), shell::wide(&format!("-elevated {}", quoted.join(" "))));
    let r = unsafe {
        ShellExecuteW(None, w!("runas"), PCWSTR(exe.as_ptr()), PCWSTR(args.as_ptr()), PCWSTR::null(), SW_SHOWNORMAL)
    };
    r.0 as usize > 32
}

fn run() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (launch, config) = parse(&args);

    // One instance: hand the request over and leave.
    let message = json!({
        "command": if launch.exit { "exit" } else { "show" },
        "search": launch.search, "hidden": launch.hidden, "new_window": launch.new_window,
    });
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }
    let answer = pipe::ask(pipe::PIPE_NAME, &message)?;
    if launch.exit || answer.as_ref().is_some_and(|a| a["ok"] == true) {
        return Ok(());
    }

    let cfg = match &config {
        Some(p) => Config::load(p)?,
        None => Config::load_or_import()?,
    };
    let admin = unsafe { IsUserAnAdmin() }.as_bool();
    if cfg.run_as_admin && cfg.use_mft && !admin && !launch.elevated && restart_elevated(&args) {
        return Ok(());
    }
    gui::run(cfg, config.unwrap_or_else(Config::default_path), launch)
}

fn main() {
    if let Err(e) = run() {
        let text = shell::wide(&format!("{e:#}"));
        unsafe { MessageBoxW(None, PCWSTR(text.as_ptr()), w!("Findwren"), MB_OK | MB_ICONERROR) };
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_options() {
        let p = |a: &[&str]| parse(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>()).0;
        assert_eq!(p(&["-s", "*.rs"]).search.as_deref(), Some("*.rs"));
        assert_eq!(p(&["/search", "a b"]).search.as_deref(), Some("a b"));
        assert_eq!(p(&["-path", "C:\\x\\"]).search.as_deref(), Some("\"C:\\x\\\" "));
        assert!(p(&["-startup"]).hidden && p(&["-exit"]).exit && p(&["-newwindow"]).new_window);
        assert_eq!(p(&["report"]).search.as_deref(), Some("report"));
        let (_, c) = parse(&["-config".into(), "F:\\f.ini".into()]);
        assert_eq!(c, Some(PathBuf::from("F:\\f.ini")));
    }
}
