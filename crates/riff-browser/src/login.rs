//! Gracefully close only the browser process we started for sign-in.
//! Closing the last window need not end the app on macOS. "I'm signed in"
//! also lets the user finish from Riff, without inspecting the login page.
use std::process::Child;
use std::time::{Duration, Instant};

#[cfg(unix)]
pub(crate) fn close(child: &Child) -> bool {
    let Ok(pid @ 1..) = libc::pid_t::try_from(child.id()) else {
        return false;
    };
    // SAFETY: the caller holds the unreaped child. Its positive pid cannot
    // be reassigned until wait(), and cannot address a process group.
    unsafe { libc::kill(pid, libc::SIGTERM) == 0 }
}

#[cfg(windows)]
pub(crate) fn close(child: &Child) -> bool {
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, IsWindowVisible, PostMessageW, WM_CLOSE,
    };

    struct Request {
        pid: u32,
        posted: bool,
    }

    unsafe extern "system" fn close_own(hwnd: HWND, data: LPARAM) -> i32 {
        let mut owner = 0;
        // SAFETY: EnumWindows invokes callbacks synchronously with the
        // address of the live request. Never read window names or content.
        unsafe {
            let request = &mut *(data as *mut Request);
            GetWindowThreadProcessId(hwnd, &mut owner);
            if owner == request.pid && IsWindowVisible(hwnd) != 0 {
                request.posted |= PostMessageW(hwnd, WM_CLOSE, 0, 0) != 0;
            }
        }
        1
    }

    let mut request = Request {
        pid: child.id(),
        posted: false,
    };
    // SAFETY: the callback retains neither the pointer nor any handles.
    unsafe { EnumWindows(Some(close_own), (&raw mut request) as LPARAM) };
    request.posted
}

/// Bound cancellation to less than the controller's two-second shutdown
/// budget. A normal confirmation always waits for the browser to exit.
pub(crate) fn finish(child: &mut Child) {
    let deadline = Instant::now() + Duration::from_millis(1200);
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}
