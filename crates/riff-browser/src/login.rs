//! Gracefully close only the browser process we started for sign-in.
//! Closing the last window need not end the app on macOS. "I'm signed in"
//! also lets the user finish from Riff, without inspecting the login page.
use std::process::Child;
use std::time::{Duration, Instant};

#[cfg(unix)]
pub(crate) fn close(child: &Child) {
    let Ok(pid @ 1..) = libc::pid_t::try_from(child.id()) else {
        return;
    };
    // SAFETY: the caller holds the unreaped child. Its positive pid cannot
    // be reassigned until wait(), and cannot address a process group.
    unsafe { libc::kill(pid, libc::SIGTERM) };
}

#[cfg(windows)]
pub(crate) fn close(child: &Child) {
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, IsWindowVisible, PostMessageW, WM_CLOSE,
    };

    unsafe extern "system" fn close_own(hwnd: HWND, pid: LPARAM) -> i32 {
        let mut owner = 0;
        // SAFETY: EnumWindows supplies the handle. Only send a normal close
        // request to windows of the live child. Never read names or content.
        unsafe {
            GetWindowThreadProcessId(hwnd, &mut owner);
            if owner == pid as u32 && IsWindowVisible(hwnd) != 0 {
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
        }
        1
    }

    // SAFETY: the callback receives the pid by value and retains no handles.
    unsafe { EnumWindows(Some(close_own), child.id() as LPARAM) };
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
