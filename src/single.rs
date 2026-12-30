//! One window for every launch (Windows only).
//!
//! The first copy creates a named pipe and listens on it. A later copy finds the pipe,
//! writes its command line to it and exits, and the first copy opens the files as tabs.
//! The pipe is local to this PC (remote clients are refused) and, with Windows' default
//! permissions, only the same user can write to it. Nothing here touches the network.

use std::sync::mpsc::Sender;
use std::time::Duration;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_NO_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, HANDLE,
    INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAG_FIRST_PIPE_INSTANCE, OPEN_EXISTING,
    PIPE_ACCESS_INBOUND,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeServerProcessId,
    WaitNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, IsIconic, SetForegroundWindow, ShowWindow, SW_RESTORE,
};

/// Longest message we will read, so a misbehaving sender can't make us allocate freely.
const MAX_MESSAGE: usize = 64 * 1024;
const GENERIC_WRITE: u32 = 0x4000_0000;

/// What this launch should do.
pub enum Role {
    /// The first copy: open the window and call [`Listener::spawn`].
    Primary(Listener),
    /// The command line went to a window that was already open: exit.
    Forwarded,
    /// Another copy owns the pipe but didn't answer: just open our own window.
    Alone,
}

pub struct Listener {
    pipe: isize,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// The pipe's name. It is per user, and per exe location, so copies of different versions
/// kept in different folders never hand files to each other.
fn pipe_name(user: &str, exe: &str) -> Vec<u16> {
    let user: String = user.chars().filter(|c| *c != '\\' && *c != '\0').collect();
    // FNV-1a of the lower-cased path (Windows paths ignore case).
    let hash = exe
        .to_lowercase()
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        });
    wide(&format!(r"\\.\pipe\PDF-Reada-{user}-{hash:016x}"))
}

/// Decides whether this is the first copy; if not, hands `message` to the first one.
pub fn claim(message: &str) -> Role {
    let user = std::env::var("USERNAME").unwrap_or_default();
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    claim_named(&pipe_name(&user, &exe), message)
}

fn claim_named(name: &[u16], message: &str) -> Role {
    // SAFETY: `name` is NUL-terminated; the other arguments are plain values or null.
    let pipe = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            PIPE_ACCESS_INBOUND | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            0,
            MAX_MESSAGE as u32,
            0,
            std::ptr::null(),
        )
    };
    if pipe != INVALID_HANDLE_VALUE {
        return Role::Primary(Listener {
            pipe: pipe as isize,
        });
    }
    // The name is taken. Give the owner a few chances to take our message.
    for _ in 0..5 {
        if send(name, message) {
            return Role::Forwarded;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Role::Alone
}

fn send(name: &[u16], message: &str) -> bool {
    // SAFETY: `name` is NUL-terminated; every handle is closed before returning.
    unsafe {
        let mut pipe = INVALID_HANDLE_VALUE;
        for _ in 0..3 {
            pipe = CreateFileW(
                name.as_ptr(),
                GENERIC_WRITE,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            );
            if pipe != INVALID_HANDLE_VALUE || GetLastError() != ERROR_PIPE_BUSY {
                break;
            }
            // The listener is between visitors; wait for it.
            WaitNamedPipeW(name.as_ptr(), 500);
        }
        if pipe == INVALID_HANDLE_VALUE {
            return false;
        }
        // We were just started by the user, so we may let the first window come forward.
        let mut server = 0u32;
        if GetNamedPipeServerProcessId(pipe, &mut server) != 0 {
            AllowSetForegroundWindow(server);
        }
        let bytes = message.as_bytes();
        let bytes = &bytes[..bytes.len().min(MAX_MESSAGE)];
        let mut sent = 0usize;
        let mut ok = true;
        while sent < bytes.len() {
            let mut n = 0u32;
            let rest = &bytes[sent..];
            if WriteFile(
                pipe,
                rest.as_ptr(),
                rest.len() as u32,
                &mut n,
                std::ptr::null_mut(),
            ) == 0
                || n == 0
            {
                ok = false;
                break;
            }
            sent += n as usize;
        }
        CloseHandle(pipe);
        ok
    }
}

impl Listener {
    /// Starts waiting for later launches on a background thread. `deliver` is called
    /// with each command line received (arguments separated by newlines).
    pub fn spawn(self, deliver: impl Fn(String) + Send + 'static) {
        std::thread::spawn(move || {
            let pipe = self.pipe as HANDLE;
            loop {
                // SAFETY: `pipe` stays valid for the life of the process (this thread
                // never closes it) and the buffers are local to each iteration.
                unsafe {
                    // ERROR_NO_DATA means a sender connected, wrote and left before we
                    // got here. What it wrote is still in the pipe, so read it.
                    let connected = ConnectNamedPipe(pipe, std::ptr::null_mut()) != 0
                        || matches!(GetLastError(), ERROR_PIPE_CONNECTED | ERROR_NO_DATA);
                    if !connected {
                        DisconnectNamedPipe(pipe);
                        std::thread::sleep(Duration::from_millis(200));
                        continue;
                    }
                    let mut message = Vec::new();
                    let mut buf = [0u8; 4096];
                    loop {
                        let mut n = 0u32;
                        let ok = ReadFile(
                            pipe,
                            buf.as_mut_ptr(),
                            buf.len() as u32,
                            &mut n,
                            std::ptr::null_mut(),
                        );
                        // A failed read is the sender hanging up: the message is complete.
                        if ok == 0 || n == 0 || message.len() >= MAX_MESSAGE {
                            break;
                        }
                        message.extend_from_slice(&buf[..n as usize]);
                    }
                    DisconnectNamedPipe(pipe);
                    deliver(String::from_utf8_lossy(&message).into_owned());
                }
            }
        });
    }
}

/// Brings a window to the front, restoring it if it was minimised.
pub fn raise(hwnd: isize) {
    let hwnd = hwnd as HANDLE;
    // SAFETY: plain calls on a window handle; a stale handle just makes them do nothing.
    unsafe {
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        }
        SetForegroundWindow(hwnd);
    }
}

/// Lets the app queue a message from the listener thread.
pub fn forwarder(
    tx: Sender<String>,
    wake: impl Fn() + Send + 'static,
) -> impl Fn(String) + Send + 'static {
    move |message| {
        if tx.send(message).is_ok() {
            wake();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn each_exe_location_gets_its_own_pipe() {
        let a = pipe_name("sam", r"C:\Tools\PDF-Reada-0.3\pdf-reada.exe");
        assert_eq!(a, pipe_name("sam", r"c:\tools\pdf-reada-0.3\PDF-READA.EXE"));
        assert_ne!(a, pipe_name("sam", r"C:\Tools\PDF-Reada-1.0\pdf-reada.exe"));
        assert_ne!(a, pipe_name("kim", r"C:\Tools\PDF-Reada-0.3\pdf-reada.exe"));
    }

    /// A second launch can be quicker than the listener thread: it connects, writes and
    /// exits before anyone is waiting for it. Its message must still arrive.
    #[test]
    fn a_message_sent_before_the_listener_is_waiting_is_kept() {
        let name = wide(&format!(
            r"\\.\pipe\PDF-Reada-test-early-{}",
            std::process::id()
        ));
        let Role::Primary(listener) = claim_named(&name, "") else {
            panic!("the first claim should win");
        };
        assert!(matches!(claim_named(&name, "early.pdf"), Role::Forwarded));

        let (tx, rx) = mpsc::channel();
        listener.spawn(forwarder(tx, || {}));
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            "early.pdf"
        );
    }

    #[test]
    fn a_second_launch_reaches_the_first() {
        let name = wide(&format!(r"\\.\pipe\PDF-Reada-test-{}", std::process::id()));
        let Role::Primary(listener) = claim_named(&name, "") else {
            panic!("the first claim should win");
        };
        let (tx, rx) = mpsc::channel();
        listener.spawn(forwarder(tx, || {}));

        assert!(matches!(
            claim_named(&name, "C:\\one.pdf\n-page\n3"),
            Role::Forwarded
        ));
        let wait = Duration::from_secs(5);
        assert_eq!(rx.recv_timeout(wait).unwrap(), "C:\\one.pdf\n-page\n3");

        // The listener keeps serving after each visitor.
        assert!(matches!(claim_named(&name, "two.pdf"), Role::Forwarded));
        assert!(matches!(claim_named(&name, ""), Role::Forwarded));
        assert_eq!(rx.recv_timeout(wait).unwrap(), "two.pdf");
        assert_eq!(rx.recv_timeout(wait).unwrap(), "");
    }
}
