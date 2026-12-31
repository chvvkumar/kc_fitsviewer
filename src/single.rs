//! Single instance via a per-user named pipe. A second launch forwards its path to the first and exits.
//! The pipe name carries the user SID. The pipe is owned by and grants access only to that SID, carries a
//! medium no-write-up label, and refuses remote clients. Before sending, the client checks that the pipe
//! server runs as the same user. Received bytes are untrusted: bounded, valid UTF-8, no NUL, absolute path,
//! otherwise ignored.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_PIPE_BUSY,
    ERROR_PIPE_CONNECTED, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, PSID, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SE_KERNEL_OBJECT,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, TokenUser, OWNER_SECURITY_INFORMATION, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, OPEN_EXISTING,
    PIPE_ACCESS_INBOUND, READ_CONTROL, SECURITY_ANONYMOUS, SECURITY_SQOS_PRESENT,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeServerProcessId, WaitNamedPipeW,
    PIPE_READMODE_MESSAGE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_MESSAGE, PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, OpenProcess, OpenProcessToken, ResetEvent, WaitForSingleObject,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::System::IO::{CancelIo, GetOverlappedResult, OVERLAPPED};

const MAX_MSG: usize = 64 * 1024;
/// A connected client must deliver its message within this time, or it is dropped.
const READ_TIMEOUT_MS: u32 = 2000;
/// How long a client keeps retrying a busy server.
const BUSY_WAIT: Duration = Duration::from_secs(5);

pub enum Instance {
    Primary(Receiver<PathBuf>),
    Forwarded,
}

/// Owned kernel handle, closed on drop.
struct Handle(HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}
fn handle(h: HANDLE) -> Option<Handle> {
    (h != 0 && h != INVALID_HANDLE_VALUE).then_some(Handle(h))
}

fn w(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn sid_string(sid: PSID) -> Option<String> {
    let mut p = std::ptr::null_mut();
    if sid.is_null() || unsafe { ConvertSidToStringSidW(sid, &mut p) } == 0 {
        return None;
    }
    let len = (0..).take_while(|&i| unsafe { *p.add(i) } != 0).count();
    let s = String::from_utf16(unsafe { std::slice::from_raw_parts(p, len) }).ok();
    unsafe { LocalFree(p as _) };
    s
}

/// String SID of the user a process runs as. None if its token cannot be read.
fn process_user_sid(process: HANDLE) -> Option<String> {
    let mut t = 0;
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut t) } == 0 {
        return None;
    }
    let t = Handle(t);
    let mut buf = [0u64; 64]; // 512 bytes, 8-aligned: TOKEN_USER plus a SID (at most 68 bytes)
    let mut n = 0;
    if unsafe { GetTokenInformation(t.0, TokenUser, buf.as_mut_ptr().cast(), 512, &mut n) } == 0 {
        return None;
    }
    sid_string(unsafe { (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid })
}

fn current_user_sid() -> Option<String> {
    process_user_sid(unsafe { GetCurrentProcess() }) // pseudo handle, nothing to close
}

/// Owner SID of the object behind a handle opened with READ_CONTROL.
fn owner_sid(h: HANDLE) -> Option<String> {
    let (mut owner, mut sd) = (std::ptr::null_mut(), std::ptr::null_mut());
    let rc = unsafe {
        GetSecurityInfo(h, SE_KERNEL_OBJECT, OWNER_SECURITY_INFORMATION, &mut owner, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), &mut sd)
    };
    if rc != 0 {
        return None;
    }
    let s = sid_string(owner);
    unsafe { LocalFree(sd as _) };
    s
}

/// True if the server end of this client pipe handle belongs to the user `sid`.
fn server_is_user(pipe: HANDLE, sid: &str) -> bool {
    let mut pid = 0;
    if unsafe { GetNamedPipeServerProcessId(pipe, &mut pid) } == 0 {
        return false;
    }
    if let Some(p) = handle(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) }) {
        if let Some(s) = process_user_sid(p.0) {
            return s == sid;
        }
    }
    // The token of an elevated server is not readable from a non-elevated client. Fall back to the pipe
    // owner: create_pipe sets it to the user SID, and only that user or a holder of SeRestorePrivilege
    // can assign it.
    owner_sid(pipe).as_deref() == Some(sid)
}

pub fn acquire(path: Option<&Path>, wake: impl Fn() + Send + 'static) -> Instance {
    match current_user_sid() {
        Some(sid) => acquire_named(&format!(r"\\.\pipe\kcfits-viewer-{sid}"), &sid, path, wake),
        None => Instance::Primary(channel().1),
    }
}

fn acquire_named(name: &str, sid: &str, path: Option<&Path>, wake: impl Fn() + Send + 'static) -> Instance {
    let wname = w(name);
    // None: the path cannot be sent (not UTF-8 or too long), so it is never forwarded; this launch opens it.
    let msg = match path {
        None => Some(String::new()),
        Some(p) => std::path::absolute(p)
            .ok()
            .and_then(|a| a.into_os_string().into_string().ok())
            .filter(|s| s.len() <= MAX_MSG),
    };
    let (tx, rx) = channel();
    // Simultaneous launches: whoever loses the race to create the pipe retries forwarding to the winner.
    for _ in 0..50 {
        if let Some(m) = &msg {
            match forward(&wname, sid, m) {
                Fwd::Sent => return Instance::Forwarded,
                Fwd::Refused => break,
                Fwd::Absent => {}
            }
        }
        if let Some(pipe) = create_pipe(&wname, sid) {
            std::thread::spawn(move || listen(pipe, tx, wake));
            return Instance::Primary(rx);
        }
        if msg.is_none() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    // The name is held by something we will not or cannot use: run as primary without a listener.
    Instance::Primary(rx)
}

fn listen(pipe: Handle, tx: Sender<PathBuf>, wake: impl Fn()) {
    let Some(ev) = handle(unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) }) else {
        return;
    };
    let p = pipe.0;
    let mut buf = vec![0u8; MAX_MSG];
    loop {
        let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
        ov.hEvent = ev.0;
        let mut n = 0u32;
        unsafe { ResetEvent(ev.0) };
        if unsafe { ConnectNamedPipe(p, &mut ov) } == 0 {
            match unsafe { GetLastError() } {
                ERROR_PIPE_CONNECTED => {}
                ERROR_NO_DATA => {} // client already wrote and left: its data is still readable
                ERROR_IO_PENDING => {
                    if unsafe { GetOverlappedResult(p, &ov, &mut n, 1) } == 0 {
                        unsafe { DisconnectNamedPipe(p) };
                        continue;
                    }
                }
                _ => break, // pipe is broken; stop listening rather than spin
            }
        }
        let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
        ov.hEvent = ev.0;
        unsafe { ResetEvent(ev.0) };
        let started = unsafe { ReadFile(p, buf.as_mut_ptr().cast(), MAX_MSG as u32, std::ptr::null_mut(), &mut ov) } != 0
            || unsafe { GetLastError() } == ERROR_IO_PENDING;
        // a client that connects and stays silent is cancelled after the timeout
        if started && unsafe { WaitForSingleObject(ev.0, READ_TIMEOUT_MS) } == WAIT_TIMEOUT {
            unsafe { CancelIo(p) };
        }
        // fails on cancel, on ERROR_MORE_DATA (oversize message) and on a client that left without sending
        let complete = started && unsafe { GetOverlappedResult(p, &ov, &mut n, 1) } != 0;
        unsafe { DisconnectNamedPipe(p) };
        if !complete {
            continue;
        }
        let Ok(s) = std::str::from_utf8(&buf[..n as usize]) else { continue };
        let path = PathBuf::from(s);
        if s.is_empty() || s.contains('\0') || !path.is_absolute() {
            continue;
        }
        if tx.send(path).is_err() {
            break;
        }
        wake();
    }
}

/// Owner and sole grantee is the user SID, so an elevated and a non-elevated instance of that user
/// both have access. Medium label with no-write-up: lower-integrity processes cannot write.
fn sddl(sid: &str) -> String {
    format!("O:{sid}D:P(A;;GA;;;{sid})S:(ML;;NW;;;ME)")
}

fn create_pipe(wname: &[u16], sid: &str) -> Option<Handle> {
    let mut sd = std::ptr::null_mut();
    let sddl = w(&sddl(sid));
    if unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), 1, &mut sd, std::ptr::null_mut()) } == 0 {
        return None;
    }
    let sa = SECURITY_ATTRIBUTES { nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: sd, bInheritHandle: 0 };
    let h = unsafe {
        CreateNamedPipeW(
            wname.as_ptr(),
            PIPE_ACCESS_INBOUND | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
            PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            0,
            MAX_MSG as u32,
            0,
            &sa,
        )
    };
    unsafe { LocalFree(sd as _) };
    handle(h)
}

#[derive(Debug, PartialEq)]
enum Fwd {
    /// A server of this user took the message.
    Sent,
    /// No server exists.
    Absent,
    /// A server exists but is not ours, stayed busy, or the write failed.
    Refused,
}

fn forward(wname: &[u16], sid: &str, msg: &str) -> Fwd {
    let deadline = Instant::now() + BUSY_WAIT;
    loop {
        let h = unsafe {
            CreateFileW(
                wname.as_ptr(),
                GENERIC_WRITE | READ_CONTROL,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                SECURITY_SQOS_PRESENT | SECURITY_ANONYMOUS,
                0,
            )
        };
        if let Some(h) = handle(h) {
            if !server_is_user(h.0, sid) {
                return Fwd::Refused;
            }
            return if msg.is_empty() || send(h.0, msg) { Fwd::Sent } else { Fwd::Refused };
        }
        match unsafe { GetLastError() } {
            ERROR_FILE_NOT_FOUND => return Fwd::Absent,
            ERROR_PIPE_BUSY if Instant::now() < deadline => unsafe { WaitNamedPipeW(wname.as_ptr(), 500) },
            _ => return Fwd::Refused,
        };
    }
}

fn send(h: HANDLE, msg: &str) -> bool {
    let mut written = 0u32;
    let ok = unsafe { WriteFile(h, msg.as_ptr().cast(), msg.len() as u32, &mut written, std::ptr::null_mut()) };
    ok != 0 && written as usize == msg.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    fn sid() -> String {
        current_user_sid().unwrap()
    }

    /// Opens a client end, retrying while the single server instance is busy.
    fn open_client(name: &str) -> Handle {
        let wn = w(name);
        for _ in 0..250 {
            let h = unsafe { CreateFileW(wn.as_ptr(), GENERIC_WRITE, 0, std::ptr::null(), OPEN_EXISTING, 0, 0) };
            if let Some(h) = handle(h) {
                return h;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("could not open {name}");
    }

    fn raw_send(name: &str, bytes: &[u8]) {
        let h = open_client(name);
        let mut n = 0;
        unsafe { WriteFile(h.0, bytes.as_ptr().cast(), bytes.len() as u32, &mut n, std::ptr::null_mut()) };
    }

    #[test]
    fn second_instance_forwards_path() {
        let name = format!(r"\\.\pipe\kcfits-selftest-{}", std::process::id());
        // The listener sends the path, then wakes: the message is always there when the wake arrives, so the
        // wake can lag the message. Wakes are counted through a channel so the test waits for each one.
        let (wake_tx, wakes) = channel();
        let Instance::Primary(rx) = acquire_named(&name, &sid(), None, move || {
            let _ = wake_tx.send(());
        }) else {
            panic!("first acquire must be primary");
        };
        let p = PathBuf::from("C:\\Astro dir\\M\u{fc}ll\\sub 1.fits");
        assert!(matches!(acquire_named(&name, &sid(), Some(&p), || {}), Instance::Forwarded));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), p);
        wakes.recv_timeout(Duration::from_secs(5)).expect("one wake per accepted message");
        assert!(matches!(acquire_named(&name, &sid(), None, || {}), Instance::Forwarded));
        // untrusted input is dropped: invalid UTF-8, a relative path, a NUL; then a good message still arrives
        raw_send(&name, &[0xff, 0xfe, 0x41]);
        raw_send(&name, b"rel\\sub.fits");
        raw_send(&name, b"C:\\a\0b.fits");
        assert!(matches!(acquire_named(&name, &sid(), Some(&p), || {}), Instance::Forwarded));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), p);
        assert!(rx.try_recv().is_err());
        // The listener handles one client at a time, so everything sent before this message was handled before
        // its wake: exactly two wakes in total, none from the empty or the rejected messages.
        wakes.recv_timeout(Duration::from_secs(5)).expect("one wake per accepted message");
        assert!(wakes.try_recv().is_err());
    }

    #[test]
    fn concurrent_launches_elect_one_primary() {
        let n = 8;
        for round in 0..60 {
            let name = format!(r"\\.\pipe\kcfits-race-{}-{round}", std::process::id());
            let bar = Arc::new(Barrier::new(n));
            let hs: Vec<_> = (0..n)
                .map(|i| {
                    let (bar, name) = (bar.clone(), name.clone());
                    std::thread::spawn(move || {
                        let p = PathBuf::from(format!("C:\\x\\{i}.fits"));
                        bar.wait();
                        (p.clone(), acquire_named(&name, &sid(), Some(&p), || {}))
                    })
                })
                .collect();
            let results: Vec<_> = hs.into_iter().map(|h| h.join().unwrap()).collect();
            let mut primary = None;
            let mut forwarded = Vec::new();
            for (p, r) in results {
                match r {
                    Instance::Primary(rx) => {
                        assert!(primary.is_none(), "round {round}: more than one primary");
                        primary = Some(rx);
                    }
                    Instance::Forwarded => forwarded.push(p),
                }
            }
            let rx = primary.unwrap_or_else(|| panic!("round {round}: no primary"));
            let mut got: Vec<_> = (0..forwarded.len()).map(|_| rx.recv_timeout(Duration::from_secs(5)).unwrap()).collect();
            got.sort();
            forwarded.sort();
            assert_eq!(got, forwarded, "round {round}");
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn sid_check() {
        let me = sid();
        assert!(me.starts_with("S-1-5-"), "{me}");
        // the listener's server process is this process
        let name = format!(r"\\.\pipe\kcfits-sid-{}", std::process::id());
        let Instance::Primary(_rx) = acquire_named(&name, &me, None, || {}) else { panic!() };
        let c = open_client(&name);
        assert!(server_is_user(c.0, &me));
        assert!(!server_is_user(c.0, "S-1-5-18"));
        drop(c);
        // the owner fallback sees the user SID that create_pipe assigned
        let wn = w(&name);
        let mut rc = None;
        for _ in 0..250 {
            rc = handle(unsafe { CreateFileW(wn.as_ptr(), GENERIC_WRITE | READ_CONTROL, 0, std::ptr::null(), OPEN_EXISTING, 0, 0) });
            if rc.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(owner_sid(rc.unwrap().0).as_deref(), Some(me.as_str()));
    }

    #[test]
    fn squatter_is_not_written_to() {
        // a plain pipe (default DACL) stands in for another user's squatter; verification is forced to fail
        let name = format!(r"\\.\pipe\kcfits-squat-{}", std::process::id());
        let wn = w(&name);
        let h = unsafe {
            CreateNamedPipeW(wn.as_ptr(), PIPE_ACCESS_INBOUND, PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT, 1, 0, 4096, 0, std::ptr::null())
        };
        let squat = handle(h).unwrap();
        let t = std::thread::spawn(move || {
            unsafe { ConnectNamedPipe(squat.0, std::ptr::null_mut()) };
            let mut buf = [0u8; 4096];
            let mut n = 0u32;
            unsafe { ReadFile(squat.0, buf.as_mut_ptr().cast(), 4096, &mut n, std::ptr::null_mut()) };
            n
        });
        let p = PathBuf::from(r"C:\secret\M31.fits");
        assert!(matches!(acquire_named(&name, "S-1-5-18", Some(&p), || {}), Instance::Primary(_)));
        assert_eq!(t.join().unwrap(), 0, "squatter received data");
    }

    #[test]
    fn silent_client_does_not_block_listener() {
        let name = format!(r"\\.\pipe\kcfits-silent-{}", std::process::id());
        let Instance::Primary(rx) = acquire_named(&name, &sid(), None, || {}) else { panic!() };
        let silent = open_client(&name);
        let p = PathBuf::from(r"C:\x\after-silent.fits");
        let t0 = Instant::now();
        assert!(matches!(acquire_named(&name, &sid(), Some(&p), || {}), Instance::Forwarded));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), p);
        assert!(t0.elapsed() < Duration::from_secs(5));
        drop(silent);
    }

    #[test]
    fn failed_write_is_not_forwarded() {
        let name = format!(r"\\.\pipe\kcfits-wfail-{}", std::process::id());
        let wn = w(&name);
        let h = unsafe {
            CreateNamedPipeW(wn.as_ptr(), PIPE_ACCESS_INBOUND, PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT, 1, 0, 4096, 0, std::ptr::null())
        };
        let server = handle(h).unwrap();
        let client = open_client(&name);
        unsafe { DisconnectNamedPipe(server.0) };
        assert!(!send(client.0, r"C:\x\lost.fits"));
    }
}
