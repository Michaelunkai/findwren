//! Named-pipe IPC: a running instance answers searches from the CLI, and a
//! second GUI launch hands its request to the first one.
//!
//! One JSON message each way per connection:
//!   {"command":"search", ...api::Request...} -> {"total":n,"entries":[...]}
//!   {"command":"show","search":"..."}        -> {"ok":true} from a GUI

use anyhow::{Result, anyhow};
use serde_json::{Value, json};
use std::sync::Arc;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_MORE_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, HANDLE, HLOCAL, LocalFree,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
};
use windows::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_MODE, FlushFileBuffers, OPEN_EXISTING, ReadFile, WriteFile,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, NAMED_PIPE_MODE, SetNamedPipeHandleState, WaitNamedPipeW,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::{PCWSTR, PWSTR};

pub const PIPE_NAME: &str = r"\\.\pipe\everything-rs";
const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;
const PIPE_TYPE_MESSAGE: u32 = 4;
const PIPE_READMODE_MESSAGE: u32 = 2;
const PIPE_WAIT: u32 = 0;
const PIPE_UNLIMITED_INSTANCES: u32 = 255;
/// Client wait for a free pipe instance, in milliseconds.
const CONNECT_TIMEOUT_MS: u32 = 50;
const CONNECT_ATTEMPTS: u32 = 20;
const BUFFER: u32 = 64 * 1024;
const MAX_REQUEST: usize = 1 << 20;

pub type Handler = Arc<dyn Fn(&Value) -> Value + Send + Sync>;

struct Pipe(HANDLE);

// The handle is owned and used by one thread at a time.
unsafe impl Send for Pipe {}

impl Drop for Pipe {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Access for SYSTEM, administrators and the current user. The default would
/// lock a normal CLI out of an instance that runs elevated for MFT access.
struct Security(PSECURITY_DESCRIPTOR);

impl Security {
    fn current_user() -> Result<Self> {
        unsafe {
            let mut token = HANDLE::default();
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
            let token = Pipe(token);
            let mut buf = [0u64; 32]; // aligned for TOKEN_USER
            let mut n = 0;
            let size = std::mem::size_of_val(&buf) as u32;
            GetTokenInformation(token.0, TokenUser, Some(buf.as_mut_ptr() as *mut _), size, &mut n)?;
            let mut sid = PWSTR::null();
            ConvertSidToStringSidW((*(buf.as_ptr() as *const TOKEN_USER)).User.Sid, &mut sid)?;
            let sddl = sid.to_string().map(|s| format!("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;{s})"));
            LocalFree(Some(HLOCAL(sid.0 as *mut _)));
            let mut sd = PSECURITY_DESCRIPTOR::default();
            ConvertStringSecurityDescriptorToSecurityDescriptorW(PCWSTR(wide(&sddl?).as_ptr()), 1, &mut sd, None)?;
            Ok(Self(sd))
        }
    }
}

impl Drop for Security {
    fn drop(&mut self) {
        unsafe {
            LocalFree(Some(HLOCAL(self.0.0)));
        }
    }
}

fn create_instance(name: &str, security: &Security) -> Result<Pipe> {
    let attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: security.0.0,
        bInheritHandle: false.into(),
    };
    let h = unsafe {
        CreateNamedPipeW(
            PCWSTR(wide(name).as_ptr()),
            FILE_FLAGS_AND_ATTRIBUTES(PIPE_ACCESS_DUPLEX),
            NAMED_PIPE_MODE(PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT),
            PIPE_UNLIMITED_INSTANCES,
            BUFFER,
            BUFFER,
            0,
            Some(&attributes),
        )
    };
    if h.is_invalid() {
        return Err(windows::core::Error::from_thread().into());
    }
    Ok(Pipe(h))
}

fn read_message(p: &Pipe, max: usize) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut chunk = vec![0u8; BUFFER as usize];
    loop {
        let mut n = 0u32;
        let r = unsafe { ReadFile(p.0, Some(&mut chunk), Some(&mut n), None) };
        out.extend_from_slice(&chunk[..n as usize]);
        if out.len() > max {
            return Err(anyhow!("pipe message too large"));
        }
        match r {
            Ok(()) => return Ok(out),
            Err(e) if e.code() == ERROR_MORE_DATA.to_hresult() => {}
            Err(e) => return Err(e.into()),
        }
    }
}

fn write_message(p: &Pipe, body: &[u8]) -> Result<()> {
    let mut n = 0u32;
    unsafe { WriteFile(p.0, Some(body), Some(&mut n), None)? };
    if n as usize != body.len() {
        return Err(anyhow!("short pipe write"));
    }
    Ok(())
}

/// Serve on a background thread; each client gets its own thread.
pub fn serve(name: &str, handler: Handler) -> Result<()> {
    let security = Security::current_user()?;
    let mut pipe = create_instance(name, &security)?;
    let name = name.to_string();
    // SECURITY: the descriptor is plain heap memory, safe to move.
    struct Shared(Security);
    unsafe impl Send for Shared {}
    let shared = Shared(security);
    std::thread::spawn(move || {
        let shared = shared;
        loop {
            let connected = match unsafe { ConnectNamedPipe(pipe.0, None) } {
                Ok(()) => true,
                Err(e) => e.code() == ERROR_PIPE_CONNECTED.to_hresult(),
            };
            // Next instance first, so there is always one to connect to.
            let next = loop {
                match create_instance(&name, &shared.0) {
                    Ok(p) => break p,
                    Err(_) => std::thread::sleep(std::time::Duration::from_millis(200)),
                }
            };
            let client = std::mem::replace(&mut pipe, next);
            if connected {
                let handler = Arc::clone(&handler);
                std::thread::spawn(move || {
                    let client = client;
                    let reply = match read_message(&client, MAX_REQUEST) {
                        Ok(b) => match serde_json::from_slice(&b) {
                            Ok(v) => handler(&v),
                            Err(e) => json!({ "error": e.to_string() }),
                        },
                        Err(_) => return,
                    };
                    if write_message(&client, reply.to_string().as_bytes()).is_ok() {
                        // Disconnecting discards data the client has not read.
                        unsafe {
                            let _ = FlushFileBuffers(client.0);
                            let _ = DisconnectNamedPipe(client.0);
                        }
                    }
                });
            }
        }
    });
    Ok(())
}

/// Send one request. `Ok(None)` when no instance is running.
pub fn ask(name: &str, request: &Value) -> Result<Option<Value>> {
    let w = wide(name);
    let mut attempt = 0;
    let pipe = loop {
        attempt += 1;
        if !unsafe { WaitNamedPipeW(PCWSTR(w.as_ptr()), CONNECT_TIMEOUT_MS) }.as_bool() {
            // Missing pipe fails at once; a busy one times out.
            let missing = std::io::Error::last_os_error().raw_os_error() == Some(2);
            if missing || attempt >= CONNECT_ATTEMPTS {
                return if missing { Ok(None) } else { Err(anyhow!("the running instance is busy")) };
            }
            continue;
        }
        const GENERIC_READ_WRITE: u32 = 0xC000_0000;
        match unsafe {
            CreateFileW(
                PCWSTR(w.as_ptr()),
                GENERIC_READ_WRITE,
                FILE_SHARE_MODE(0),
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                None,
            )
        } {
            Ok(h) => break Pipe(h),
            Err(e) if e.code() == ERROR_PIPE_BUSY.to_hresult() && attempt < CONNECT_ATTEMPTS => {}
            Err(e) => return Err(anyhow!("cannot reach the running instance: {e}")),
        }
    };
    let mode = NAMED_PIPE_MODE(PIPE_READMODE_MESSAGE);
    unsafe { SetNamedPipeHandleState(pipe.0, Some(&mode), None, None)? };
    write_message(&pipe, request.to_string().as_bytes())?;
    let reply: Value = serde_json::from_slice(&read_message(&pipe, usize::MAX)?)?;
    match reply["error"].as_str() {
        Some(e) => Err(anyhow!("{e}")),
        None => Ok(Some(reply)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constants_match_spec() {
        assert_eq!(PIPE_NAME, "\\\\.\\pipe\\everything-rs");
        assert_eq!(
            (PIPE_ACCESS_DUPLEX, PIPE_TYPE_MESSAGE, PIPE_READMODE_MESSAGE, PIPE_WAIT, PIPE_UNLIMITED_INSTANCES),
            (3, 4, 2, 0, 255)
        );
        assert_eq!(CONNECT_TIMEOUT_MS, 50);
    }

    #[test]
    fn messages_round_trip_beyond_one_buffer() {
        let name = format!(r"\\.\pipe\everything-rs-test-{}", std::process::id());
        assert!(ask(&name, &json!({})).unwrap().is_none(), "no server yet");
        serve(
            &name,
            Arc::new(|v: &Value| match v["command"].as_str() {
                Some("big") => json!({ "data": "x".repeat(300_000) }),
                Some("fail") => json!({ "error": "nope" }),
                _ => json!({ "echo": v }),
            }),
        )
        .unwrap();
        let r = ask(&name, &json!({"command": "show", "search": "é*.txt"})).unwrap().unwrap();
        assert_eq!(r["echo"]["search"], "é*.txt");
        let big = ask(&name, &json!({"command": "big"})).unwrap().unwrap();
        assert_eq!(big["data"].as_str().unwrap().len(), 300_000);
        assert_eq!(ask(&name, &json!({"command": "fail"})).unwrap_err().to_string(), "nope");

        let clients: Vec<_> = (0..8)
            .map(|i| {
                let name = name.clone();
                std::thread::spawn(move || ask(&name, &json!({ "n": i })).unwrap().unwrap()["echo"]["n"] == i)
            })
            .collect();
        assert!(clients.into_iter().all(|c| c.join().unwrap()));
    }
}
