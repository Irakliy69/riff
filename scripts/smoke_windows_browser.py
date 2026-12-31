"""Windows CI checks for browser sign-in. Never use an existing profile.

By default, run the local Rust handoff test with the installed browsers.
The opt-in --live check opens only the empty public Deezer form. Identify
readiness only from the title of our own window. Never print window text,
URL parameters or browser output. No credentials or music are used.
"""
import argparse
import ctypes
from ctypes import wintypes
import os
from pathlib import Path
import subprocess
import tempfile
import time


def windows(pid):
    api = ctypes.windll.user32
    result = []

    @ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)
    def visit(handle, _):
        hwnd = wintypes.HWND(handle)
        owner = wintypes.DWORD()
        api.GetWindowThreadProcessId(hwnd, ctypes.byref(owner))
        if owner.value == pid and api.IsWindowVisible(hwnd):
            title = ctypes.create_unicode_buffer(256)
            api.GetWindowTextW(hwnd, title, len(title))
            result.append((hwnd, title.value))
        return True

    api.EnumWindows(visit, 0)
    return result


def check_login(program, label):
    with tempfile.TemporaryDirectory(prefix="Riff windows ", ignore_cleanup_errors=True) as profile:
        options = [program, "--user-data-dir=" + profile, "--no-first-run",
                   "--no-default-browser-check", "--disable-background-mode",
                   "--new-window", "https://account.deezer.com/en/login/"]
        start = time.monotonic()
        with subprocess.Popen(options, stdin=subprocess.DEVNULL,
                              stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as browser:
            matched = closed = False
            seen = set()
            try:
                while browser.poll() is None and time.monotonic() - start < 25:
                    for _, title in windows(browser.pid):
                        if "Deezer" in title and "://" not in title:
                            matched = True
                            break
                        known = ("New Tab", "Welcome", "Google Chrome", "Microsoft Edge", "Error")
                        seen.add(next((k for k in known if k in title), "other" if title else "empty"))
                    if matched:
                        break
                    time.sleep(0.15)
            finally:
                elapsed = time.monotonic() - start
                if browser.poll() is None:
                    for handle, _ in windows(browser.pid):
                        ctypes.windll.user32.PostMessageW(handle, 0x0010, 0, 0)  # WM_CLOSE
                    try:
                        closed = browser.wait(timeout=8) == 0
                    except subprocess.TimeoutExpired:
                        browser.kill()
                        browser.wait()
                print(f"{label}: page={matched}, closed={closed}, before={sorted(seen)}, "
                      f"time={elapsed:.1f}s, exit={browser.returncode}", flush=True)
            return matched and closed


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--live", action="store_true", help="Open the public Deezer sign-in page")
    args = parser.parse_args()
    if os.name != "nt" or os.getenv("GITHUB_ACTIONS") != "true" or os.getenv("RUNNER_ENVIRONMENT") != "github-hosted":
        raise SystemExit("Run the Windows login check on a disposable GitHub runner.")
    roots = [Path(os.environ[key]) for key in ("ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA")]
    browsers = {}
    for label, rel in [("Chrome", "Google/Chrome/Application/chrome.exe"),
                       ("Edge", "Microsoft/Edge/Application/msedge.exe")]:
        for root in roots:
            if (root / rel).is_file():
                browsers[label] = root / rel
                break
    if not browsers:
        raise SystemExit("Missing installed Chrome or Edge")
    for name, program in browsers.items():
        print(f"Testing {name}", flush=True)
        if args.live:
            if not check_login(program, name):
                raise SystemExit(f"Deezer sign-in failed with {name}")
        else:
            subprocess.run(["cargo", "test", "--locked", "-p", "riff-browser",
                            "playback_uses_only_the_fresh_window", "--", "--ignored", "--nocapture"],
                           env={**os.environ, "CHROMIUM": str(program)}, check=True, timeout=360)


if __name__ == "__main__":
    main()
